//! Token-Oriented Object Notation, the shape everything prints in.
//!
//! The point is token cost. JSON spends a field name on every value of every
//! row; TOON states the field names once as a header and then prints rows, which
//! is most of the saving on exactly the output a task list produces. Internals
//! stay ordinary Rust and are converted here, at the boundary, so nothing
//! upstream has to think about it.
//!
//! ```text
//! tasks[2]{id,title,state}:
//!   a1b2c3d4,write the docs,actionable
//!   e5f6a7b8,"deploy, then tell Sam",blocked
//! ```
//!
//! Only the three shapes this CLI needs are implemented: a table, a block of
//! key/value lines, and a bare list. A general encoder would be more code and
//! no more useful.

/// Build one document, section by section.
#[derive(Default)]
pub struct Doc {
    out: String,
}

impl Doc {
    pub fn new() -> Self {
        Self::default()
    }

    /// A table: a header naming the columns, then one line per row.
    ///
    /// The count in the header is what lets a reader know the list ended without
    /// counting lines, which matters when the rows themselves are being skimmed.
    pub fn table(&mut self, name: &str, columns: &[&str], rows: &[Vec<String>]) -> &mut Self {
        self.out.push_str(&format!(
            "{name}[{}]{{{}}}:\n",
            rows.len(),
            columns.join(",")
        ));
        for row in rows {
            let cells: Vec<String> = row.iter().map(|c| quote(c)).collect();
            self.out.push_str(&format!("  {}\n", cells.join(",")));
        }
        self
    }

    /// A named block of `key: value` lines, for a single object.
    pub fn fields(&mut self, name: &str, pairs: &[(&str, String)]) -> &mut Self {
        self.out.push_str(&format!("{name}:\n"));
        for (key, value) in pairs {
            // A blank value would leave a dangling key, which reads as missing
            // data rather than as an empty field.
            if value.is_empty() {
                continue;
            }
            self.out.push_str(&format!("  {key}: {}\n", quote(value)));
        }
        self
    }

    /// A bare list, for suggestions and other unstructured lines.
    pub fn list(&mut self, name: &str, items: &[String]) -> &mut Self {
        if items.is_empty() {
            return self;
        }
        self.out
            .push_str(&format!("{name}[{}]:\n", items.len()));
        for item in items {
            self.out.push_str(&format!("  {item}\n"));
        }
        self
    }

    /// One `key: value` line at the top level.
    pub fn line(&mut self, key: &str, value: impl AsRef<str>) -> &mut Self {
        self.out
            .push_str(&format!("{key}: {}\n", value.as_ref()));
        self
    }

    pub fn render(&self) -> String {
        self.out.clone()
    }
}

/// Wrap a cell in quotes when leaving it bare would be ambiguous.
///
/// Commas separate cells and newlines separate rows, so a value containing
/// either has to be quoted or the row silently gains a column — which a reader
/// would parse confidently and wrongly. Leading or trailing space is quoted for
/// the same reason: it survives, rather than being trimmed away by whoever reads
/// it back.
fn quote(value: &str) -> String {
    let needs = value.is_empty()
        || value.contains([',', '"', '\n', '\r', ':'])
        || value.trim() != value;
    if !needs {
        return value.to_string();
    }
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn a_table_states_its_columns_once_and_its_length_up_front() {
        let mut doc = Doc::new();
        doc.table(
            "tasks",
            &["id", "title", "state"],
            &[row(&["a1b2c3d4", "write the docs", "actionable"])],
        );
        assert_eq!(
            doc.render(),
            "tasks[1]{id,title,state}:\n  a1b2c3d4,write the docs,actionable\n"
        );
    }

    #[test]
    fn an_empty_table_still_announces_itself() {
        // The header is what makes an empty result definite rather than a
        // question — nothing printed would read as "the command failed".
        let mut doc = Doc::new();
        doc.table("tasks", &["id", "title"], &[]);
        assert_eq!(doc.render(), "tasks[0]{id,title}:\n");
    }

    #[test]
    fn a_comma_in_a_value_is_quoted_so_the_row_keeps_its_shape() {
        // Left bare, this row would parse as four cells and be believed.
        let mut doc = Doc::new();
        doc.table("tasks", &["id", "title"], &[row(&["a1", "deploy, then tell Sam"])]);
        assert_eq!(doc.render(), "tasks[1]{id,title}:\n  a1,\"deploy, then tell Sam\"\n");
    }

    #[test]
    fn quotes_and_newlines_are_escaped_rather_than_passed_through() {
        let mut doc = Doc::new();
        doc.table("t", &["v"], &[row(&["say \"hi\"\nthen go"])]);
        assert_eq!(doc.render(), "t[1]{v}:\n  \"say \\\"hi\\\"\\nthen go\"\n");
    }

    #[test]
    fn an_empty_cell_is_quoted_so_it_is_visibly_empty() {
        let mut doc = Doc::new();
        doc.table("t", &["a", "b"], &[row(&["x", ""])]);
        assert_eq!(doc.render(), "t[1]{a,b}:\n  x,\"\"\n");
    }

    #[test]
    fn surrounding_space_survives_the_round_trip() {
        let mut doc = Doc::new();
        doc.table("t", &["v"], &[row(&["  padded  "])]);
        assert!(doc.render().contains("\"  padded  \""));
    }

    #[test]
    fn fields_skip_what_is_empty_rather_than_leaving_a_dangling_key() {
        let mut doc = Doc::new();
        doc.fields(
            "task",
            &[
                ("title", "write the docs".to_string()),
                ("notes", String::new()),
                ("state", "actionable".to_string()),
            ],
        );
        assert_eq!(
            doc.render(),
            "task:\n  title: write the docs\n  state: actionable\n"
        );
    }

    #[test]
    fn an_empty_list_prints_nothing_at_all() {
        // Suggestions are optional; an empty `help[0]:` header is pure noise.
        let mut doc = Doc::new();
        doc.list("help", &[]);
        assert_eq!(doc.render(), "");
    }

    #[test]
    fn sections_accumulate_in_the_order_they_were_added() {
        let mut doc = Doc::new();
        doc.table("tasks", &["id"], &[row(&["a1"])])
            .list("help", &["Run 'dagdo view a1'".to_string()]);
        assert_eq!(
            doc.render(),
            "tasks[1]{id}:\n  a1\nhelp[1]:\n  Run 'dagdo view a1'\n"
        );
    }
}
