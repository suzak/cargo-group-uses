//! The files of a target: its root file and the files its `mod` declarations load, as `cargo fmt` finds them
//!
//! A module's file is found as rustc finds it (<https://doc.rust-lang.org/reference/items/modules.html>):
//! `mod a;` in `src/lib.rs` (or a `mod.rs`) is `src/a.rs` or `src/a/mod.rs`; in `src/b.rs` it is `src/b/a.rs`
//! or `src/b/a/mod.rs`. Inline modules add their name to the directory, and `#[path]` names the file.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The files of the module tree whose root is `root`, canonicalized
pub fn tree(root: &Path) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    load(root, true, &mut files);
    files
}

/// Adds a module's file and the files of its submodules. `owns_directory`: its submodules are next to it (a
/// crate root, a `mod.rs`, or a file named by `#[path]`), not in a directory named after it
fn load(file: &Path, owns_directory: bool, files: &mut BTreeSet<PathBuf>) {
    let Ok(file) = std::fs::canonicalize(file) else {
        return;
    };
    if !files.insert(file.clone()) {
        return;
    }
    // A file that cannot be read or parsed is reported when it is checked
    let Ok(source) = std::fs::read_to_string(&file) else {
        return;
    };
    let Ok(parsed) = syn::parse_file(&source) else {
        return;
    };
    let dir = file.parent().unwrap_or(Path::new("")).to_owned();
    let base = match owns_directory {
        true => dir.clone(),
        false => dir.join(file.file_stem().unwrap_or_default()),
    };
    declarations(&parsed.items, &dir, &base, false, files);
}

/// Loads the modules declared in `items`. `base` is where `mod a;` looks for `a`; `#[path]` is relative to `dir`
/// (the file's directory) outside inline modules, and to `base` inside them
fn declarations(
    items: &[syn::Item],
    dir: &Path,
    base: &Path,
    inline: bool,
    files: &mut BTreeSet<PathBuf>,
) {
    for item in items {
        let module = match item {
            syn::Item::Mod(module) => module,
            // `cfg_if! { if #[cfg(unix)] { mod unix; } else { ... } }` declares modules in its branches
            syn::Item::Macro(item)
                if item
                    .mac
                    .path
                    .segments
                    .last()
                    .is_some_and(|last| last.ident == "cfg_if") =>
            {
                for items in branches(item.mac.tokens.clone()) {
                    declarations(&items, dir, base, inline, files);
                }
                continue;
            }
            _ => continue,
        };
        let name = module.ident.to_string();
        let name = name.strip_prefix("r#").unwrap_or(&name);
        let paths = path_attributes(&module.attrs);
        match &module.content {
            Some((_, items)) => {
                let base = base.join(paths.first().map_or(name, String::as_str));
                declarations(items, dir, &base, true, files);
            }
            None => match paths.is_empty() {
                // Each file a `#[path]` or `#[cfg_attr(..., path = ...)]` names, for any configuration
                false => {
                    let relative_to = if inline { base } else { dir };
                    for path in paths {
                        let file = relative_to.join(path);
                        if file.is_file() {
                            load(&file, true, files);
                        }
                    }
                }
                true => {
                    let file = base.join(format!("{name}.rs"));
                    if file.is_file() {
                        load(&file, false, files);
                    } else {
                        let file = base.join(name).join("mod.rs");
                        if file.is_file() {
                            load(&file, true, files);
                        } else if !module.attrs.iter().any(|attribute| {
                            attribute.path().is_ident("cfg")
                                || attribute.path().is_ident("cfg_attr")
                        }) {
                            eprintln!(
                                "warning: the file of `mod {name};` is not found in {}",
                                base.display()
                            );
                        }
                    }
                }
            },
        }
    }
}

/// The files of `#[path = "..."]` and of `#[cfg_attr(condition, path = "...")]`
fn path_attributes(attributes: &[syn::Attribute]) -> Vec<String> {
    let mut paths = Vec::new();
    for attribute in attributes {
        if attribute.path().is_ident("cfg_attr") {
            // `cfg_attr(condition, attribute, ...)`, possibly nested
            let mut stack: Vec<syn::Meta> = cfg_attr_attributes(attribute.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            ));
            while let Some(meta) = stack.pop() {
                match meta {
                    syn::Meta::List(list) if list.path.is_ident("cfg_attr") => {
                        stack.extend(cfg_attr_attributes(list.parse_args_with(
                            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                        )));
                    }
                    meta => paths.extend(path_value(&meta)),
                }
            }
        } else {
            paths.extend(path_value(&attribute.meta));
        }
    }
    paths
}

/// The attributes of a `cfg_attr`, after its condition
fn cfg_attr_attributes(
    metas: syn::Result<syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>>,
) -> Vec<syn::Meta> {
    metas.map_or_else(|_| Vec::new(), |metas| metas.into_iter().skip(1).collect())
}

fn path_value(meta: &syn::Meta) -> Option<String> {
    match meta {
        syn::Meta::NameValue(syn::MetaNameValue {
            path,
            value:
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(value),
                    ..
                }),
            ..
        }) if path.is_ident("path") => Some(value.value()),
        _ => None,
    }
}

/// The items of each branch of `cfg_if!`: its `{ ... }` groups
fn branches(tokens: proc_macro2::TokenStream) -> Vec<Vec<syn::Item>> {
    tokens
        .into_iter()
        .filter_map(|tree| match tree {
            proc_macro2::TokenTree::Group(group)
                if group.delimiter() == proc_macro2::Delimiter::Brace =>
            {
                syn::parse2::<syn::File>(group.stream())
                    .ok()
                    .map(|file| file.items)
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `files` (path, contents) under a fresh directory
    fn layout(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("cargo-group-uses-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, contents) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        root
    }

    fn relative(root: &Path, files: BTreeSet<PathBuf>) -> Vec<String> {
        let root = std::fs::canonicalize(root).unwrap();
        files
            .iter()
            .map(|file| file.strip_prefix(&root).unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn modules_are_found_as_rustc_finds_them() {
        let root = layout(
            "tree",
            &[
                (
                    "src/lib.rs",
                    "mod a; mod b; mod inline { mod c; } #[path = \"other/d.rs\"] mod d;",
                ),
                ("src/a.rs", "mod nested;"),
                ("src/a/nested.rs", ""),
                ("src/b/mod.rs", "mod e;"),
                ("src/b/e.rs", ""),
                ("src/inline/c.rs", ""),
                ("src/other/d.rs", "mod f;"),
                ("src/other/f.rs", ""),
                ("src/fixture.rs", "use broken::Order;"),
                (
                    "src/main.rs",
                    "#[cfg_attr(unix, path = \"plat/unix.rs\")] #[cfg_attr(not(unix), path = \"plat/other.rs\")] mod imp; cfg_if::cfg_if! { if #[cfg(unix)] { mod g; } else { mod h; } }",
                ),
                ("src/plat/unix.rs", ""),
                ("src/plat/other.rs", ""),
                ("src/g.rs", ""),
                ("src/h.rs", ""),
            ],
        );
        let files = tree(&root.join("src/lib.rs"));
        assert_eq!(
            relative(&root, files),
            [
                "src/a/nested.rs",
                "src/a.rs",
                "src/b/e.rs",
                "src/b/mod.rs",
                "src/inline/c.rs",
                "src/lib.rs",
                "src/other/d.rs",
                "src/other/f.rs",
            ]
        );
        let files = tree(&root.join("src/main.rs"));
        assert_eq!(
            relative(&root, files),
            [
                "src/g.rs",
                "src/h.rs",
                "src/main.rs",
                "src/plat/other.rs",
                "src/plat/unix.rs"
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
