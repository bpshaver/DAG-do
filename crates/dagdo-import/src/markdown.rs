//! Markdown task-list parsing.
//!
//! Line-oriented and deliberately forgiving: unrecognised lines are skipped so
//! a page of notes can be pasted whole and only the tasks come out.

use dagdo_model::Status;

use crate::{Import, ImportedTask, Ref};

/// Tabs count as this many columns when working out nesting.
const TAB_WIDTH: usize = 4;

pub fn parse(text: &str) -> Import {
    // A document with no bullets at all is treated as a plain list, one task
    // per line — the "just paste some names in" case. Once any bullet appears,
    // unmarked lines are prose and get skipped.
    let has_bullets = text.lines().any(|line| bullet_body(line).is_some());

    let mut tasks: Vec<ImportedTask> = Vec::new();
    // (indent, index) of the innermost task at each level.
    let mut open: Vec<(usize, usize)> = Vec::new();

    for line in text.lines() {
        let Some((indent, body)) = task_line(line, has_bullets) else {
            continue;
        };
        let (status, rest) = strip_checkbox(body);
        let (label, rest) = extract_label(rest);
        let (after, rest) = extract_after(&rest);
        let title = rest.trim().to_string();
        if title.is_empty() {
            continue;
        }

        // Anything indented at or beyond this level is a sibling or an aunt,
        // so it can no longer be a parent.
        while open.last().is_some_and(|(open_at, _)| *open_at >= indent) {
            open.pop();
        }

        tasks.push(ImportedTask {
            title,
            status,
            label,
            parent: open.last().map(|(_, index)| *index),
            after,
        });
        open.push((indent, tasks.len() - 1));
    }

    Import { tasks }
}

/// Split a line into (indent, content) if it is a task at all.
fn task_line(line: &str, has_bullets: bool) -> Option<(usize, &str)> {
    if line.trim().is_empty() {
        return None;
    }
    let indent = indent_width(line);

    if let Some(body) = bullet_body(line) {
        return Some((indent, body));
    }
    if has_bullets {
        // Prose in a document that also contains a list.
        return None;
    }
    // Headings are never tasks, even in a plain list.
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        return None;
    }
    Some((indent, trimmed))
}

fn indent_width(line: &str) -> usize {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { TAB_WIDTH } else { 1 })
        .sum()
}

/// The text after a `-`, `*` or `+` bullet, if the line has one.
fn bullet_body(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))?;
    Some(rest)
}

fn strip_checkbox(body: &str) -> (Status, &str) {
    let trimmed = body.trim_start();
    let Some(rest) = trimmed.strip_prefix('[') else {
        return (Status::Open, trimmed);
    };
    let mut chars = rest.chars();
    let (Some(mark), Some(']')) = (chars.next(), chars.next()) else {
        return (Status::Open, trimmed);
    };
    let status = match mark {
        'x' | 'X' => Status::Done,
        // `~` alongside `-`, since some outliners use it for abandoned.
        '-' | '~' => Status::Dropped,
        _ => Status::Open,
    };
    (status, rest[2..].trim_start())
}

/// Pull `{#label}` out of the title.
fn extract_label(text: &str) -> (Option<String>, String) {
    let Some(open) = text.find("{#") else {
        return (None, text.to_string());
    };
    let Some(close) = text[open..].find('}').map(|i| open + i) else {
        return (None, text.to_string());
    };
    let label = text[open + 2..close].trim().to_string();
    let mut remainder = String::with_capacity(text.len());
    remainder.push_str(&text[..open]);
    remainder.push_str(&text[close + 1..]);
    if label.is_empty() {
        return (None, text.to_string());
    }
    (Some(label), remainder)
}

/// Pull `@after(a, b)` out of the title.
///
/// Comma-separated because a task may wait on several things at once — the
/// fan-in that makes this a DAG rather than a tree.
fn extract_after(text: &str) -> (Vec<Ref>, String) {
    let Some(open) = text.find("@after(") else {
        return (Vec::new(), text.to_string());
    };
    let Some(close) = text[open..].find(')').map(|i| open + i) else {
        return (Vec::new(), text.to_string());
    };
    let refs = text[open + "@after(".len()..close]
        .split(',')
        .filter_map(Ref::parse)
        .collect();

    let mut remainder = String::with_capacity(text.len());
    remainder.push_str(&text[..open]);
    remainder.push_str(&text[close + 1..]);
    (refs, remainder)
}
