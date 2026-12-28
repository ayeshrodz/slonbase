//! Text files that pair cases with the SQL they give, so that a change to the SQL shows up as
//! a difference in a file.
//!
//! A file holds cases separated by blank lines. A case is made of comment lines (`#`), input
//! lines (`name: value`, continued on indented lines) and result lines (`>`), which come last. The test writes the result lines itself: run it with
//! `UPDATE_FIXED_SQL=1` after adding a case or changing the SQL on purpose, and review the
//! difference. What a test would ignore is refused.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The environment variable that rewrites the result lines.
const UPDATE: &str = "UPDATE_FIXED_SQL";

/// Results longer than this are broken before the keywords of [`BREAKS`].
const WIDTH: usize = 96;

const BREAKS: [&str; 10] = [
    " AND ", " OR ", " FROM ", " WHERE ", " JOIN ", " LEFT ", " CROSS ", " UNION ", " WHEN ",
    " ELSE ",
];

/// The inputs of a case, in the order they are written.
pub struct Case(Vec<(String, String)>);

impl Case {
    pub fn new(inputs: &[(&str, &str)]) -> Self {
        Self(
            inputs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        )
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn inputs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// The directory `tests/fixtures/{name}`.
pub fn fixtures(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// The `name:` a line starts with.
fn input(line: &str) -> Option<(&str, &str)> {
    let (name, value) = line.split_once(':')?;
    let named = !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    (named && (value.is_empty() || value.starts_with(' '))).then(|| (name, value.trim()))
}

/// One result as the file holds it: a long one over several lines, the later ones indented.
fn written(result: &str, out: &mut Vec<String>) {
    let mut starts: Vec<usize> = BREAKS
        .iter()
        .flat_map(|word| result.match_indices(word).map(|(at, _)| at))
        // (`LEFT JOIN` stays together)
        .filter(|&at| !result[..at].ends_with(" LEFT") && !result[..at].ends_with(" CROSS"))
        // (at the first of several spaces, so that no line ends in one)
        .map(|at| result[..at].trim_end_matches(' ').len())
        .filter(|&at| at > 0)
        .collect();
    starts.sort_unstable();
    starts.dedup();
    starts.push(result.len());
    let mut line = String::new();
    let mut from = 0;
    let mut indent = "> ";
    for to in starts {
        let piece = &result[from..to];
        if !line.is_empty() && line.len() + piece.len() > WIDTH {
            out.push(format!("{indent}{line}"));
            indent = ">     ";
            // (the space the line is broken at)
            line = piece[1..].to_string();
        } else {
            line.push_str(piece);
        }
        from = to;
    }
    out.push(format!("{indent}{line}"));
}

/// Whether to write the result lines, from the value of [`UPDATE`].
fn updating(value: Option<OsString>, ci: bool) -> bool {
    let update = value.is_some_and(|value| value == "1");
    assert!(
        !(update && ci),
        "{UPDATE}=1 rewrites the stored text: not in CI"
    );
    update
}

/// Checks every `.txt` file of `dir`: `render` gives the results of a case, or `None` for a
/// block that only sets something for the cases after it. `begin` is called for each file.
pub fn check<S>(
    dir: &Path,
    begin: impl Fn() -> S,
    render: impl Fn(&mut S, &Case) -> Option<Vec<String>>,
) {
    let update = updating(std::env::var_os(UPDATE), std::env::var_os("CI").is_some());
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "{}: no cases", dir.display());

    let mut changed = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap().replace("\r\n", "\n");
        let mut state = begin();
        let mut blocks = Vec::new();
        for block in text.split("\n\n").map(|b| b.trim_matches('\n')) {
            if block.is_empty() {
                continue;
            }
            let mut kept = Vec::new();
            let mut inputs: Vec<(String, String)> = Vec::new();
            let mut expected = Vec::new();
            for line in block.lines() {
                let refuse =
                    |why: &str| -> ! { panic!("{}: {why}: {line:?} in\n{block}", file.display()) };
                if line.trim().is_empty() {
                    refuse("a line of only spaces (an empty line separates cases)");
                }
                if line.starts_with('>') {
                    expected.push(line.to_string());
                    continue;
                }
                kept.push(line.to_string());
                if line.starts_with('#') {
                    continue;
                }
                // (which would not be part of what gave them)
                if !expected.is_empty() {
                    refuse("an input after the results");
                }
                match input(line) {
                    Some((name, _)) if inputs.iter().any(|(given, _)| given == name) => {
                        refuse("an input given twice")
                    }
                    Some((name, value)) => inputs.push((name.into(), value.into())),
                    None => match inputs.last_mut() {
                        Some(last) if line.starts_with(' ') => {
                            last.1.push('\n');
                            last.1.push_str(line);
                        }
                        _ => refuse("neither an input nor indented under one"),
                    },
                }
            }
            let mut got = Vec::new();
            if !inputs.is_empty()
                && let Some(results) = render(&mut state, &Case(inputs))
            {
                for result in results {
                    written(&result, &mut got);
                }
            }
            if got != expected {
                changed.push(format!(
                    "{}\n{}\nstored:\n{}\nnow:\n{}",
                    file.display(),
                    kept.join("\n"),
                    expected.join("\n"),
                    got.join("\n")
                ));
            }
            kept.extend(got);
            blocks.push(kept.join("\n"));
        }
        if update {
            std::fs::write(file, blocks.join("\n\n") + "\n").unwrap();
        }
    }
    assert!(
        update || changed.is_empty(),
        "{} cases give other SQL than stored; if on purpose, run with {UPDATE}=1 and review the \
         difference:\n\n{}",
        changed.len(),
        changed.join("\n\n")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks a file of one case whose only result is `x`.
    fn checked(text: &str) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cases.txt"), text).unwrap();
        check(dir.path(), || (), |(), _| Some(vec!["x".into()]));
    }

    #[test]
    fn a_case_of_inputs_and_results_is_read() {
        checked("# a case\nfilter: a\n  and more\n> x\n\nfilter: b\n> x\n");
    }

    #[test]
    #[should_panic(expected = "given twice")]
    fn an_input_given_twice_is_refused() {
        checked("filter: a\nfilter: b\n> x\n");
    }

    #[test]
    #[should_panic(expected = "after the results")]
    fn an_input_after_the_results_is_refused() {
        checked("filter: a\n> x\nsort: b\n");
    }

    #[test]
    #[should_panic(expected = "only spaces")]
    fn a_line_of_spaces_is_refused() {
        checked("filter: a\n  \nsort: b\n> x\n");
    }

    #[test]
    #[should_panic(expected = "neither an input nor indented")]
    fn a_misspelt_input_is_refused() {
        checked("filter: a\nAs: client\n> x\n");
    }

    #[test]
    fn only_1_rewrites_the_results() {
        assert!(updating(Some("1".into()), false));
        for value in [None, Some(""), Some("0"), Some("true")] {
            assert!(!updating(value.map(Into::into), false), "{value:?}");
        }
    }

    #[test]
    #[should_panic(expected = "in CI")]
    fn results_are_not_rewritten_in_ci() {
        updating(Some("1".into()), true);
    }

    #[test]
    fn long_results_break_before_keywords() {
        let mut out = Vec::new();
        written("short AND sweet", &mut out);
        assert_eq!(out, ["> short AND sweet"]);
        out.clear();
        let long = format!("SELECT {} LEFT JOIN b ON TRUE", "a".repeat(90));
        written(&long, &mut out);
        assert_eq!(
            out,
            [
                format!("> SELECT {}", "a".repeat(90)),
                ">     LEFT JOIN b ON TRUE".to_string()
            ]
        );
    }
}
