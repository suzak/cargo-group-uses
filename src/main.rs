//! `cargo group-uses [--fix] [--manifest-path PATH] [FILE...]`
//!
//! Checks that the `use` declarations of each file are grouped and merged as configured in `Cargo.toml`
//! (`[workspace.metadata.group-uses]`), and with `--fix` rewrites them. Without files, it checks the files of
//! every target of the workspace members. Run `cargo fmt` afterwards to sort within the groups.

mod config;
mod imports;
mod modules;

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cargo_metadata::{Metadata, MetadataCommand, Package};

use crate::{
    config::Config,
    imports::{Crates, process},
};

const USAGE: &str = "usage: cargo group-uses [--fix] [--manifest-path PATH] [FILE...]";

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(2)
        }
    }
}

struct Options {
    fix: bool,
    manifest_path: Option<PathBuf>,
    files: Vec<PathBuf>,
}

fn options() -> Result<Options, String> {
    let mut args = std::env::args().skip(1).peekable();
    // As a cargo subcommand, cargo passes the subcommand's name first
    if args.peek().map(String::as_str) == Some("group-uses") {
        args.next();
    }
    let mut options = Options {
        fix: false,
        manifest_path: None,
        files: Vec::new(),
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fix" => options.fix = true,
            "--manifest-path" => {
                let path = args.next().ok_or(USAGE)?;
                options.manifest_path = Some(path.into());
            }
            "-h" | "--help" => return Err(USAGE.into()),
            flag if flag.starts_with('-') => return Err(format!("unknown option {flag}\n{USAGE}")),
            file => options.files.push(file.into()),
        }
    }
    Ok(options)
}

/// Whether every file is (now) as configured
fn run() -> Result<bool, String> {
    let options = options()?;
    let metadata = metadata(options.manifest_path.as_deref())?;
    let mut crates = Crates {
        workspace: metadata
            .workspace_packages()
            .iter()
            .flat_map(|package| library_names(package))
            .chain(renamed_members(&metadata))
            .collect(),
        external: external_names(&metadata),
        own: HashSet::new(),
    };
    let is_crate = |matcher: &str| {
        ["std", "core", "alloc"]
            .iter()
            .copied()
            .chain(crates.workspace.iter().map(String::as_str))
            .chain(crates.external.iter().map(String::as_str))
            .any(|name| Config::names(matcher, name))
    };
    // The files of every target of the workspace members, following `mod` declarations as `cargo fmt` does: a
    // file no target loads (a fixture, a test case) is not Rust code of the workspace
    let modules: BTreeSet<PathBuf> = metadata
        .workspace_packages()
        .iter()
        .flat_map(|package| &package.targets)
        .flat_map(|target| modules::tree(target.src_path.as_std_path()))
        .collect();
    let files: Vec<PathBuf> = match options.files.is_empty() {
        true => modules.into_iter().collect(),
        false => options
            .files
            .into_iter()
            .filter(|file| {
                let loaded = std::fs::canonicalize(file).is_ok_and(|file| modules.contains(&file));
                if !loaded {
                    eprintln!(
                        "{}: skipped: not a module of any target of the workspace",
                        file.display()
                    );
                }
                loaded
            })
            .collect(),
    };

    let mut clean = true;
    for path in files {
        let source = std::fs::read_to_string(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let owner = owner(&metadata, &path);
        let config = config(&metadata, owner)?;
        config.validate(is_crate)?;
        crates.own = owner
            .map(library_names)
            .map_or_else(HashSet::new, |names| names.collect());
        let outcome = match process(&source, &config, &crates) {
            Ok(outcome) => outcome,
            // Not Rust that syn reads (a fixture, a newer syntax): nothing to check
            Err(error) => {
                eprintln!("warning: {}: not parsed, skipped: {error}", path.display());
                continue;
            }
        };
        let remaining = match (options.fix, outcome.fixed) {
            (true, Some(fixed)) => {
                // `process` checked the fix; what it still finds is reported
                let remaining = process(&fixed, &config, &crates)
                    .map_err(|error| {
                        format!("{}: the fix does not parse: {error}", path.display())
                    })?
                    .findings;
                std::fs::write(&path, &fixed)
                    .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
                println!("fixed {}", path.display());
                remaining
            }
            _ => outcome.findings,
        };
        for finding in &remaining {
            println!("{}:{}: {}", path.display(), finding.line, finding.message);
        }
        clean &= remaining.is_empty();
    }
    Ok(clean)
}

/// The workspace with its dependencies for the host resolved (offline, from the lock file as it is: a build has
/// downloaded them), or without them when they cannot be resolved
fn metadata(manifest_path: Option<&Path>) -> Result<Metadata, String> {
    let command = |offline: bool| {
        let mut command = MetadataCommand::new();
        if let Some(path) = manifest_path {
            command.manifest_path(path);
        }
        match offline {
            // `--locked`: a check must not write the lock file
            true => {
                let mut options = vec!["--offline".to_owned(), "--locked".to_owned()];
                options.extend(host().map(|host| format!("--filter-platform={host}")));
                command.other_options(options)
            }
            false => command.no_deps(),
        };
        command.exec()
    };
    command(true).or_else(|error| {
        eprintln!(
            "warning: the dependencies are not resolved ({error}); a dependency whose library is named \
             differently from its package is not recognized"
        );
        command(false).map_err(|error| format!("failed to read the workspace: {error}"))
    })
}

/// The names workspace members are used by when another member renames its dependency on them
/// (`util2 = { path = "../util", package = "util" }`)
fn renamed_members(metadata: &Metadata) -> Vec<String> {
    let members: HashSet<&str> = metadata
        .workspace_packages()
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    metadata
        .workspace_packages()
        .iter()
        .flat_map(|package| &package.dependencies)
        .filter(|dependency| {
            dependency.path.is_some() && members.contains(dependency.name.as_str())
        })
        .filter_map(|dependency| {
            dependency
                .rename
                .as_ref()
                .map(|rename| rename.replace('-', "_"))
        })
        .collect()
}

/// The host's target triple, as `rustc -vV` reports it
fn host() -> Option<String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = std::process::Command::new(rustc).arg("-vV").output().ok()?;
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_owned)
}

/// The names the workspace members use their dependencies by (and `proc_macro`, `test`): as declared (a
/// package's name, or its rename), and as resolved for the host (a library's name, such as `md5` of `md-5`)
fn external_names(metadata: &Metadata) -> HashSet<String> {
    let members: HashSet<_> = metadata.workspace_members.iter().collect();
    let declared = metadata
        .workspace_packages()
        .into_iter()
        .flat_map(|package| &package.dependencies)
        .map(|dependency| {
            dependency
                .rename
                .as_ref()
                .unwrap_or(&dependency.name)
                .replace('-', "_")
        });
    let resolved = metadata
        .resolve
        .iter()
        .flat_map(|resolve| &resolve.nodes)
        .filter(|node| members.contains(&node.id))
        .flat_map(|node| &node.deps)
        .map(|dep| dep.name.clone());
    declared
        .chain(resolved)
        .chain(["proc_macro", "test"].map(String::from))
        .collect()
}

/// The names a package's library is used by (the package's name and its library target's, with `_`)
fn library_names(package: &Package) -> impl Iterator<Item = String> + '_ {
    let targets = package
        .targets
        .iter()
        .filter(|target| target.is_lib() || target.is_proc_macro())
        .map(|target| target.name.replace('-', "_"));
    std::iter::once(package.name.replace('-', "_")).chain(targets)
}

/// The workspace member a file belongs to: the one with the deepest directory containing it
fn owner<'m>(metadata: &'m Metadata, path: &Path) -> Option<&'m Package> {
    let path = std::fs::canonicalize(path).ok()?;
    metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|package| {
            let dir = std::fs::canonicalize(package.manifest_path.parent()?).ok()?;
            path.starts_with(&dir)
                .then_some((dir.components().count(), package))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, package)| package)
}

/// `[package.metadata.group-uses]` of the file's package, `[workspace.metadata.group-uses]`, or
/// `[package.metadata.group-uses]` of the root package
fn config(metadata: &Metadata, owner: Option<&Package>) -> Result<Config, String> {
    let of = |package: &Package| package.metadata.get("group-uses").cloned();
    match owner
        .and_then(of)
        .or_else(|| metadata.workspace_metadata.get("group-uses").cloned())
        .or_else(|| metadata.root_package().and_then(of))
    {
        Some(value) => serde_json::from_value(value)
            .map_err(|error| format!("invalid group-uses config: {error}")),
        None => Ok(Config::default()),
    }
}
