//! The cases in `tests/golden/<case>/`: `input.rs` is checked, its findings are `findings.txt` and its fix is
//! `output.rs` (absent when it is not rewritten). `case.toml` sets what differs from `tests/golden/default.toml`.
//! `SNAPSHOTS=overwrite cargo test` writes what the cases now give.

use std::path::{Path, PathBuf};

use super::*;
use crate::config::Group;

/// The project a case is in, and its groups
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    workspace: Option<Vec<String>>,
    external: Option<Vec<String>>,
    own: Option<Vec<String>>,
    groups: Option<Vec<Group>>,
}

impl Case {
    fn read(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            }
            Err(_) => Self::default(),
        }
    }

    /// `self` with what `case` sets
    fn with(self, case: Self) -> Self {
        Self {
            workspace: case.workspace.or(self.workspace),
            external: case.external.or(self.external),
            own: case.own.or(self.own),
            groups: case.groups.or(self.groups),
        }
    }

    fn crates(&self) -> Crates {
        let set = |names: &Option<Vec<String>>| names.iter().flatten().cloned().collect();
        Crates {
            workspace: set(&self.workspace),
            external: set(&self.external),
            own: set(&self.own),
        }
    }

    fn config(&self) -> Config {
        Config {
            groups: self.groups.clone().unwrap_or_default(),
        }
    }
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn report(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|finding| format!("{}: {}\n", finding.line, finding.message))
        .collect()
}

/// One test per case (`golden::input_01_<case>_input_rs`); a new case is found when the tests are built
#[rstest::rstest]
fn golden(
    #[base_dir = "tests/golden"]
    #[files("*/input.rs")]
    input: PathBuf,
) {
    let dir = input.parent().unwrap();
    let assert = snapbox::Assert::new().action_env(snapbox::assert::DEFAULT_ACTION_ENV);
    let overwrite =
        std::env::var(snapbox::assert::DEFAULT_ACTION_ENV).as_deref() == Ok("overwrite");
    let case =
        Case::read(&golden_dir().join("default.toml")).with(Case::read(&dir.join("case.toml")));
    let (config, crates) = (case.config(), case.crates());
    let outcome = process(&std::fs::read_to_string(&input).unwrap(), &config, &crates).unwrap();
    let expected = |file: &str| snapbox::Data::read_from(&dir.join(file), None).raw();
    assert.eq(report(&outcome.findings), expected("findings.txt"));
    let output = dir.join("output.rs");
    match outcome.fixed {
        Some(fixed) => {
            assert.eq(fixed.as_str(), expected("output.rs"));
            // snapbox shows the difference but normalizes newlines; a byte order mark and `\r\n` count too
            assert_eq!(
                fixed,
                std::fs::read_to_string(&output).unwrap(),
                "not byte for byte"
            );
            // A fix is final: fixing it again finds nothing
            let again = process(&fixed, &config, &crates).unwrap();
            assert_eq!(again.findings, [], "the fix is not final");
            assert!(again.fixed.is_none());
        }
        None if overwrite && output.exists() => std::fs::remove_file(output).unwrap(),
        None => assert!(!output.exists(), "not rewritten"),
    }
}

#[test]
fn verify_rejects_a_rewrite_that_changes_anything_but_the_layout() {
    let original = syn::parse_file("use std::fmt;\nuse crate::Error;\nfn f() {}\n").unwrap();
    assert_eq!(
        verify(&original, "use crate::Error;\n\nuse std::fmt;\nfn f() {}\n"),
        Ok(())
    );
    assert_eq!(
        verify(&original, "use crate::Error;\nfn f() {}\n"),
        Err("change what is imported")
    );
    assert_eq!(
        verify(&original, "use std::fmt;\nuse crate::Error;\nfn g() {}\n"),
        Err("change code other than the use declarations")
    );
    assert_eq!(verify(&original, "use std::fmt\n"), Err("not parse"));
}
