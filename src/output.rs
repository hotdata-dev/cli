//! Output conventions shared by every command: `-o json|yaml` rendering and
//! the stderr/stdout helpers for errors, hints, and empty listings.

pub mod table;

/// Render a value for `-o json|yaml`, or fall through to the human branch.
/// One definition so the json-println / yaml-print convention cannot drift
/// between the (many) commands that support all three formats.
pub fn render<T: serde::Serialize>(output: &str, value: &T, human: impl FnOnce()) {
    match output {
        "json" => println!("{}", serde_json::to_string_pretty(value).unwrap()),
        "yaml" => print!("{}", to_yaml(value)),
        _ => human(),
    }
}

/// The one place `-o yaml` text is produced (newline-terminated).
pub fn to_yaml<T: serde::Serialize>(value: &T) -> String {
    yaml_serde::to_string(value).unwrap()
}

/// Fatal command-layer error: the message the user can act on, then exit 1.
pub fn fail(msg: &str) -> ! {
    use crate::style::Stylize;
    eprintln!("{}", format!("error: {msg}").red());
    std::process::exit(1);
}

/// A closing hint under a detail view or ack — always dark grey, always the
/// next command to run.
pub fn hint(msg: &str) {
    use crate::style::Stylize;
    println!("{}", msg.dark_grey());
}

/// An empty-listing notice. Goes to **stderr** so `-o table | …` pipelines see
/// an empty stdout rather than prose.
pub fn empty_notice(msg: &str) {
    use crate::style::Stylize;
    eprintln!("{}", msg.dark_grey());
}

#[cfg(test)]
mod tests {
    use super::to_yaml;
    use serde_json::{Value, json};

    /// `-o yaml` is scripted against, so its exact text is a contract: a
    /// different YAML library must not requote or refold what users parse.
    #[test]
    fn yaml_output_text_is_stable() {
        for (value, want) in [
            // A listing: sequence of mappings, nulls, booleans, numbers.
            (
                json!([
                    {"expires_at": null, "id": "db1", "is_default": true, "rows": 42},
                    {"expires_at": "2026-12-28T00:00:00Z", "id": "db2", "is_default": false, "rows": 1.5},
                ]),
                "- expires_at: null\n  id: db1\n  is_default: true\n  rows: 42\n\
                 - expires_at: 2026-12-28T00:00:00Z\n  id: db2\n  is_default: false\n  rows: 1.5\n",
            ),
            // Empty and nested containers.
            (json!([]), "[]\n"),
            (json!({}), "{}\n"),
            (json!(null), "null\n"),
            (
                json!({"columns": ["a", "b"], "none": [], "opts": {}, "rows": [[1, null], [2, "x"]]}),
                "columns:\n- a\n- b\nnone: []\nopts: {}\nrows:\n- - 1\n  - null\n- - 2\n  - x\n",
            ),
            // Numbers at the edges of i64/u64/f64.
            (
                json!([u64::MAX, i64::MIN, 1.0, 1e21, 1e-7]),
                "- 18446744073709551615\n- -9223372036854775808\n- 1.0\n- 1e21\n- 1e-7\n",
            ),
            // Strings that look like another type stay strings.
            (
                json!([
                    "true", "null", "~", "", "123", "1.5", "0x1f", "0123", "no", "y"
                ]),
                "- 'true'\n- 'null'\n- '~'\n- ''\n- '123'\n- '1.5'\n- '0x1f'\n- '0123'\n- no\n- y\n",
            ),
            // Strings that need quoting.
            (
                json!([
                    "a: b",
                    "a #b",
                    "- d",
                    " pad ",
                    "it's",
                    "\"q\"",
                    "tab\tx",
                    "\u{1b}[31m"
                ]),
                "- 'a: b'\n- 'a #b'\n- '- d'\n- ' pad '\n- it's\n- '\"q\"'\n- \"tab\\tx\"\n- \"\\e[31m\"\n",
            ),
            // Multi-line text (SQL, error bodies), with and without a final newline.
            (
                json!({"sql": "SELECT *\n  FROM t", "text": "one\ntwo\n"}),
                "sql: |-\n  SELECT *\n    FROM t\ntext: |\n  one\n  two\n",
            ),
            (
                json!({"name": "caf\u{e9} \u{6f22}\u{5b57} \u{1f980}"}),
                "name: caf\u{e9} \u{6f22}\u{5b57} \u{1f980}\n",
            ),
        ] {
            let got = to_yaml(&value);
            assert_eq!(got, want, "for {value}");
            let back: Value = yaml_serde::from_str(&got).unwrap();
            assert_eq!(back, value, "did not round-trip: {got}");
        }

        // A long line is never folded.
        let long = "word ".repeat(100) + "end";
        assert_eq!(to_yaml(&json!({ "m": long })), format!("m: {long}\n"));
    }
}
