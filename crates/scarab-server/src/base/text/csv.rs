//! A list as CSV to save: what an access review and the repository differences
//! share.

use axum::http::{header, HeaderValue};
use axum::response::Response;

/// One CSV row with its line end.
pub(crate) fn row<S: AsRef<str>>(cells: &[S]) -> String {
    let cells: Vec<String> = cells.iter().map(|c| cell(c.as_ref())).collect();
    cells.join(",") + "\r\n"
}

/// One CSV cell. People choose their own names, and a spreadsheet runs a cell
/// that starts with one of these as a formula, quoted or not.
fn cell(value: &str) -> String {
    let guard = match value.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r' | '\n') => "'",
        // Their full-width forms, which some spreadsheets read alike.
        Some('\u{ff1d}' | '\u{ff0b}' | '\u{ff0d}' | '\u{ff20}') => "'",
        _ => "",
    };
    format!("\"{guard}{}\"", value.replace('"', "\"\""))
}

/// Unix ms as RFC 3339, in UTC.
pub(crate) fn utc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// `response` as the file `scarab-<what>-<of>-<day>.<extension>`, which nothing
/// on the way keeps.
pub(crate) fn download(
    mut response: Response,
    what: &str,
    of: &[&str],
    read_at: i64,
    extension: &str,
) -> Response {
    let day = utc(read_at);
    let day = day.split('T').next().unwrap_or_default();
    // Names go into a header: only what a file name takes as it is.
    let of: String = of
        .join("-")
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '-',
        })
        .collect();
    let name = format!("attachment; filename=\"scarab-{what}-{of}-{day}.{extension}\"");
    let headers = response.headers_mut();
    if let Ok(name) = HeaderValue::from_str(&name) {
        headers.insert(header::CONTENT_DISPOSITION, name);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a handle that a spreadsheet runs, and one that ends its cell and
    /// writes the next.
    #[test]
    fn a_cell_is_quoted_and_never_starts_a_formula() {
        for (value, wanted) in [
            ("ada", "\"ada\""),
            ("", "\"\""),
            ("=1+1", "\"'=1+1\""),
            ("+1", "\"'+1\""),
            ("-1", "\"'-1\""),
            ("@SUM(A1)", "\"'@SUM(A1)\""),
            ("\tx", "\"'\tx\""),
            ("\rx", "\"'\rx\""),
            ("\n=1", "\"'\n=1\""),
            ("\u{ff1d}1", "\"'\u{ff1d}1\""),
            ("a=b", "\"a=b\""),
            ("a\",\"=b", "\"a\"\",\"\"=b\""),
            ("a\nb,c", "\"a\nb,c\""),
        ] {
            assert_eq!(cell(value), wanted, "{value:?}");
        }
    }
}
