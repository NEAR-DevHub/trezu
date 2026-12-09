//! CSV helpers shared by the export endpoints.

/// Format a text value as one CSV field.
///
/// Spreadsheets run a cell as a formula when it starts with `=`, `+`, `-`,
/// `@`, tab or carriage return. User-controlled text (names, notes, token
/// symbols) is prefixed with `'` in that case so it opens as plain text.
/// The field is then quoted when it contains a comma, quote or line break.
///
/// Use this only for text columns: it would also turn a negative number
/// such as `-5` into text.
pub fn csv_field(value: &str) -> String {
    let neutralized;
    let value = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        neutralized = format!("'{value}");
        neutralized.as_str()
    } else {
        value
    };

    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::csv_field;

    #[test]
    fn leaves_plain_text_alone() {
        assert_eq!(csv_field("rent"), "rent");
        assert_eq!(csv_field("alice.near"), "alice.near");
        assert_eq!(csv_field(""), "");
    }

    #[test]
    fn quotes_commas_quotes_and_line_breaks() {
        assert_eq!(csv_field("payroll, Q3"), "\"payroll, Q3\"");
        assert_eq!(csv_field("says \"hi\""), "\"says \"\"hi\"\"\"");
        assert_eq!(csv_field("a\nb"), "\"a\nb\"");
        assert_eq!(csv_field("a\rb"), "\"a\rb\"");
    }

    #[test]
    fn neutralizes_formula_prefixes() {
        assert_eq!(csv_field("=1+1"), "'=1+1");
        assert_eq!(csv_field("+1"), "'+1");
        assert_eq!(csv_field("-1"), "'-1");
        assert_eq!(csv_field("@SUM(2,2) qa test"), "\"'@SUM(2,2) qa test\"");
        assert_eq!(csv_field("\tx"), "'\tx");
        assert_eq!(csv_field("\rx"), "\"'\rx\"");
    }

    #[test]
    fn neutralizes_then_escapes_quotes() {
        assert_eq!(
            csv_field("=HYPERLINK(\"http://x\",\"y\")"),
            "\"'=HYPERLINK(\"\"http://x\"\",\"\"y\"\")\""
        );
    }

    #[test]
    fn only_checks_the_first_character() {
        assert_eq!(csv_field("a=b"), "a=b");
        assert_eq!(csv_field("note - paid"), "note - paid");
    }
}
