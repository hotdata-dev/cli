//! Output conventions shared by every command: `-o json|yaml` rendering and
//! the stderr/stdout helpers for errors, hints, and empty listings.

pub mod table;

/// Render a value for `-o json|yaml`, or fall through to the human branch.
/// One definition so the json-println / yaml-print convention cannot drift
/// between the (many) commands that support all three formats.
pub fn render<T: serde::Serialize>(output: &str, value: &T, human: impl FnOnce()) {
    match output {
        "json" => println!("{}", serde_json::to_string_pretty(value).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(value).unwrap()),
        _ => human(),
    }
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
