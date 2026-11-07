//! Finding the runs of `use` declarations in a file, checking them against a [`Config`], and rewriting them
//!
//! A rewrite is written only when the file still parses, everything but the `use` declarations is unchanged,
//! each scope imports the same paths, and no comment is lost ([`verify`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use proc_macro2::LineColumn;
use quote::ToTokens as _;
use syn::{spanned::Spanned as _, visit::Visit, visit_mut::VisitMut};

use crate::config::{Category, Config, Granularity};

/// What the crates of a project are, for telling the categories apart (names as written in paths, with `_`)
#[derive(Debug, Default, Clone)]
pub struct Crates {
    /// The workspace members' libraries
    pub workspace: HashSet<String>,
    /// The crates the workspace members depend on (by the names they use), and the toolchain's crates other
    /// than `std`
    pub external: HashSet<String>,
    /// The library of the package the file belongs to: its tests, examples and binaries use it as their own
    /// crate
    pub own: HashSet<String>,
}

/// A problem in a file, with the line it is on
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub message: String,
}

/// The findings in a source, and the source with the runs rewritten (when anything could be rewritten safely)
pub struct Outcome {
    pub findings: Vec<Finding>,
    pub fixed: Option<String>,
}

pub fn process(source: &str, config: &Config, crates: &Crates) -> Result<Outcome, syn::Error> {
    // syn reads past a byte order mark, so positions are relative to the text after it
    let (bom, body) = match source.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", source),
    };
    let newline = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let file = syn::parse_file(body)?;
    let lines = LineStarts::new(body);
    let mut scopes = Scopes {
        crates,
        scopes: Vec::new(),
        stack: Vec::new(),
    };
    scopes.visit_file(&file);

    let mut findings = Vec::new();
    let mut edits = Vec::new();
    for scope in &scopes.scopes {
        for run in runs(body, &lines, scope) {
            let checked = check(body, &run, config, crates, scope, newline);
            findings.extend(checked.findings);
            if let Some(replacement) = checked.replacement {
                edits.push((run.start, run.end, replacement));
            }
        }
    }
    findings.sort_by_key(|finding| finding.line);
    if edits.is_empty() {
        return Ok(Outcome {
            findings,
            fixed: None,
        });
    }
    let mut fixed = body.to_owned();
    edits.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    for (start, end, replacement) in edits {
        fixed.replace_range(start..end, &replacement);
    }
    match verify(&file, &fixed) {
        Ok(()) => Ok(Outcome {
            findings,
            fixed: Some(format!("{bom}{fixed}")),
        }),
        Err(reason) => {
            findings.push(Finding {
                line: 1,
                message: format!("not rewritten: the rewrite would {reason} (a bug in group-uses)"),
            });
            Ok(Outcome {
                findings,
                fixed: None,
            })
        }
    }
}

// ---- Scopes and names ----

/// The scopes of a file (the file, inline modules, blocks)
struct Scopes<'ast, 'c> {
    crates: &'c Crates,
    scopes: Vec<Scope<'ast>>,
    /// The scope each enclosing module or block opened
    stack: Vec<usize>,
}

struct Scope<'ast> {
    /// The `use` items next to each other in the scope's list of items or statements
    uses: Vec<Uses<'ast>>,
    /// What each name in scope refers to
    names: HashMap<String, Binding>,
    /// A glob import from another crate (`use other::*;`) is in scope; a name that is neither a crate nor
    /// declared in scope may come from it
    foreign_glob: bool,
}

/// `use` items next to each other, and the end of the item or statement before them (comments above them
/// start after it)
struct Uses<'ast> {
    after: Option<LineColumn>,
    items: Vec<&'ast syn::ItemUse>,
}

/// An item of a scope, or another statement of a block, and its span
type Entry<'ast> = (Option<&'ast syn::Item>, proc_macro2::Span);

#[derive(Debug, Clone)]
enum Binding {
    /// An item declared in scope (a module, a type, a function, ...)
    Local,
    /// A name brought in by `use` or `extern crate`, as a path's root
    Alias { root: String, leading_colon: bool },
}

impl<'ast> Scopes<'ast, '_> {
    /// Opens a scope; it sees the names of the enclosing one if `inherit`
    fn open(&mut self, entries: &[Entry<'ast>], inherit: bool) {
        let parent = self.stack.last().map(|&i| &self.scopes[i]);
        // A module sees its parent's names only through `use super::*`
        let inherit = inherit
            || entries.iter().any(|(item, _)| match item {
                Some(syn::Item::Use(item)) => leaves_of(item)
                    .iter()
                    .any(|leaf| leaf.path == ["super"] && leaf.item == Item::Glob),
                _ => false,
            });
        let mut scope = Scope {
            uses: Vec::new(),
            names: match (inherit, parent) {
                (true, Some(parent)) => parent.names.clone(),
                _ => HashMap::new(),
            },
            foreign_glob: inherit && parent.is_some_and(|parent| parent.foreign_glob),
        };
        let mut current = Vec::new();
        let mut after = None;
        let mut previous_end = None;
        let mut globs = Vec::new();
        for &(item, span) in entries {
            if let Some(name) = item.and_then(item_name) {
                scope.names.insert(name, Binding::Local);
            }
            match item {
                Some(syn::Item::ExternCrate(item)) => {
                    let name = unraw(&item.ident.to_string());
                    let bound = match &item.rename {
                        Some((_, rename)) => unraw(&rename.to_string()),
                        None => name.clone(),
                    };
                    // `extern crate self as name;` names the crate itself
                    let binding = match name.as_str() {
                        "self" => Binding::Alias {
                            root: "crate".into(),
                            leading_colon: false,
                        },
                        _ => Binding::Alias {
                            root: name,
                            leading_colon: true,
                        },
                    };
                    if bound != "_" {
                        scope.names.insert(bound, binding);
                    }
                }
                Some(syn::Item::Use(item)) => {
                    for leaf in leaves_of(item) {
                        match leaf.bound_name() {
                            Some(bound) => {
                                scope.names.insert(
                                    bound,
                                    Binding::Alias {
                                        root: unraw(&leaf.root()),
                                        leading_colon: item.leading_colon.is_some(),
                                    },
                                );
                            }
                            None if leaf.item == Item::Glob => {
                                globs.push((unraw(&leaf.root()), item.leading_colon.is_some()))
                            }
                            None => {}
                        }
                    }
                    if current.is_empty() {
                        after = previous_end;
                    }
                    current.push(item);
                    previous_end = Some(span.end());
                    continue;
                }
                _ => {}
            }
            if !current.is_empty() {
                scope.uses.push(Uses {
                    after,
                    items: std::mem::take(&mut current),
                });
            }
            previous_end = Some(span.end());
        }
        if !current.is_empty() {
            scope.uses.push(Uses {
                after,
                items: current,
            });
        }
        scope.foreign_glob |= globs.iter().any(|(root, leading_colon)| {
            matches!(
                scope.category(root, *leading_colon, self.crates),
                Some(Category::Std | Category::External | Category::Workspace)
            )
        });
        self.scopes.push(scope);
    }

    fn within(&mut self, visit: impl FnOnce(&mut Self)) {
        self.stack.push(self.scopes.len() - 1);
        visit(self);
        self.stack.pop();
    }
}

impl<'ast> Visit<'ast> for Scopes<'ast, '_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        self.open(&item_entries(&file.items), false);
        self.within(|this| syn::visit::visit_file(this, file));
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        match &module.content {
            Some((_, items)) => {
                self.open(&item_entries(items), false);
                self.within(|this| syn::visit::visit_item_mod(this, module));
            }
            None => syn::visit::visit_item_mod(self, module),
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        // Other statements separate the items: `use a; let x = a(); use b;` is two runs
        let entries: Vec<_> = block
            .stmts
            .iter()
            .map(|stmt| match stmt {
                syn::Stmt::Item(item) => (Some(item), item.span()),
                stmt => (None, stmt.span()),
            })
            .collect();
        // A block sees the names of the module or block it is in
        self.open(&entries, true);
        self.within(|this| syn::visit::visit_block(this, block));
    }
}

fn item_entries(items: &[syn::Item]) -> Vec<Entry<'_>> {
    items.iter().map(|item| (Some(item), item.span())).collect()
}

impl Scope<'_> {
    /// The category of a path's root; `None` when it cannot be told: the root is not a crate or a name in
    /// scope, and a glob import from another crate may have brought it in
    fn category(&self, root: &str, leading_colon: bool, crates: &Crates) -> Option<Category> {
        self.category_within(root, leading_colon, crates, 0)
    }

    fn category_within(
        &self,
        root: &str,
        leading_colon: bool,
        crates: &Crates,
        depth: usize,
    ) -> Option<Category> {
        // `::name` is always a crate
        if leading_colon {
            return Some(crate_category(root, crates).unwrap_or(Category::External));
        }
        if matches!(root, "crate" | "self" | "super") {
            return Some(Category::Crate);
        }
        match self.names.get(root) {
            Some(Binding::Local) => return Some(Category::Crate),
            // `use chrono;` brings the crate itself in
            Some(Binding::Alias {
                root: origin,
                leading_colon: false,
            }) if origin == root => {}
            // A name brought in by `use` is where it came from (a loop of aliases is local)
            Some(Binding::Alias {
                root: origin,
                leading_colon,
            }) if depth < 8 => {
                return self.category_within(origin, *leading_colon, crates, depth + 1);
            }
            Some(Binding::Alias { .. }) => return Some(Category::Crate),
            None => {}
        }
        match crate_category(root, crates) {
            Some(category) => Some(category),
            None if self.foreign_glob => None,
            // A name in scope that is not a crate: a module or an item of an enclosing scope
            None => Some(Category::Crate),
        }
    }
}

fn crate_category(root: &str, crates: &Crates) -> Option<Category> {
    match root {
        "std" | "core" | "alloc" => Some(Category::Std),
        _ if crates.own.contains(root) => Some(Category::Crate),
        _ if crates.workspace.contains(root) => Some(Category::Workspace),
        _ if crates.external.contains(root) => Some(Category::External),
        _ => None,
    }
}

fn item_name(item: &syn::Item) -> Option<String> {
    let ident = match item {
        syn::Item::Mod(item) => &item.ident,
        syn::Item::Struct(item) => &item.ident,
        syn::Item::Enum(item) => &item.ident,
        syn::Item::Union(item) => &item.ident,
        syn::Item::Trait(item) => &item.ident,
        syn::Item::TraitAlias(item) => &item.ident,
        syn::Item::Type(item) => &item.ident,
        syn::Item::Fn(item) => &item.sig.ident,
        syn::Item::Const(item) => &item.ident,
        syn::Item::Static(item) => &item.ident,
        syn::Item::Macro(item) => item.ident.as_ref()?,
        _ => return None,
    };
    Some(unraw(&ident.to_string()))
}

fn unraw(ident: &str) -> String {
    ident.strip_prefix("r#").unwrap_or(ident).to_owned()
}

// ---- Leaves ----

/// One imported path of a declaration. `a::b::{self}` is not `a::b`: it imports the module `b` only, where `a::b`
/// imports a function or a macro named `b` too
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Leaf {
    path: Vec<String>,
    item: Item,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Item {
    Name(String, Option<String>),
    Glob,
}

impl Leaf {
    fn root(&self) -> String {
        match (self.path.first(), &self.item) {
            (Some(root), _) => root.clone(),
            (None, Item::Name(name, _)) => name.clone(),
            (None, Item::Glob) => String::new(),
        }
    }

    /// The module a declaration of module granularity groups the leaf by: its path, or the name itself for a
    /// single segment (`use std;`), as rustfmt does
    fn module(&self) -> Vec<String> {
        match (&self.item, self.path.is_empty()) {
            (Item::Name(name, _), true) => vec![name.clone()],
            _ => self.path.clone(),
        }
    }

    /// The module a declaration of top-module granularity groups the leaf by: the crate's module the leaf is
    /// in (`std::collections` for `std::collections::hash_map::RandomState`). A name right under the crate is
    /// that module when the group imports from it (`std::fmt` and `std::fmt::Display` are
    /// `std::fmt::{self, Display}`), otherwise the crate (`std::{env, fmt}`)
    fn top_module(&self, tops: &HashSet<Vec<String>>) -> Vec<String> {
        match (&self.item, &self.path[..]) {
            (_, [root, module, ..]) => vec![root.clone(), module.clone()],
            (Item::Name(name, _), [root]) if tops.contains(&[root.clone(), name.clone()][..]) => {
                vec![root.clone(), name.clone()]
            }
            _ => self.module(),
        }
    }

    /// The name the leaf brings into scope
    fn bound_name(&self) -> Option<String> {
        match &self.item {
            Item::Name(_, Some(rename)) if rename == "_" => None,
            Item::Name(_, Some(rename)) => Some(unraw(rename)),
            Item::Name(name, None) if name == "self" => self.path.last().map(|last| unraw(last)),
            Item::Name(name, None) => Some(unraw(name)),
            Item::Glob => None,
        }
    }
}

fn leaves_of(item: &syn::ItemUse) -> Vec<Leaf> {
    let mut leaves = Vec::new();
    flatten(&item.tree, &mut Vec::new(), &mut leaves);
    leaves
}

fn flatten(tree: &syn::UseTree, path: &mut Vec<String>, leaves: &mut Vec<Leaf>) {
    match tree {
        syn::UseTree::Path(tree) => {
            path.push(tree.ident.to_string());
            flatten(&tree.tree, path, leaves);
            path.pop();
        }
        syn::UseTree::Name(name) => leaves.push(Leaf {
            path: path.clone(),
            item: Item::Name(name.ident.to_string(), None),
        }),
        syn::UseTree::Rename(rename) => leaves.push(Leaf {
            path: path.clone(),
            item: Item::Name(rename.ident.to_string(), Some(rename.rename.to_string())),
        }),
        syn::UseTree::Glob(_) => leaves.push(Leaf {
            path: path.clone(),
            item: Item::Glob,
        }),
        syn::UseTree::Group(group) => {
            for tree in &group.items {
                flatten(tree, path, leaves);
            }
        }
    }
}

// ---- Runs ----

struct LineStarts(Vec<usize>);

impl LineStarts {
    fn new(source: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
        Self(starts)
    }

    /// The byte offset of a line and a column (in characters)
    fn offset(&self, source: &str, at: LineColumn) -> usize {
        let line_start = self.0[at.line - 1];
        source[line_start..]
            .char_indices()
            .nth(at.column)
            .map_or(source.len(), |(i, _)| line_start + i)
    }
}

/// Declarations next to each other, with only whitespace and their own comments between
struct Run<'a> {
    start: usize,
    end: usize,
    units: Vec<Unit<'a>>,
    /// Why the run cannot be rewritten, if it cannot
    stuck: Option<&'static str>,
    indent: &'a str,
}

/// A declaration with the comments that belong to it: whole comment lines right above it, and a comment after
/// it on its line
struct Unit<'a> {
    /// From the first comment line above to the end of the trailing comment
    text: &'a str,
    line: usize,
    visibility: String,
    leading_colon: bool,
    leaves: Vec<Leaf>,
    /// Moved as written: it has attributes or comments
    verbatim: bool,
    /// Blank lines separate it from the unit before
    blank_before: bool,
}

fn runs<'a>(body: &'a str, lines: &LineStarts, scope: &Scope) -> Vec<Run<'a>> {
    scope
        .uses
        .iter()
        .map(|uses| run(body, lines, uses))
        .collect()
}

fn line_start(body: &str, at: usize) -> usize {
    body[..at].rfind('\n').map_or(0, |i| i + 1)
}

/// The end of the line `at` is on, before `\r\n` or `\n`
fn line_end(body: &str, at: usize) -> usize {
    let end = body[at..].find('\n').map_or(body.len(), |i| at + i);
    match body[..end].ends_with('\r') {
        true => end - 1,
        false => end,
    }
}

/// A line of a comment that can belong to a declaration: not an inner doc comment (`//!`), which documents the
/// module
fn is_comment_line(line: &str) -> bool {
    let line = line.trim();
    if line.starts_with("//!") || line.starts_with("/*!") {
        return false;
    }
    line.starts_with("//")
        || (line.starts_with("/*")
            && line.ends_with("*/")
            && line[2..].find("*/") == Some(line.len() - 4))
}

fn run<'a>(body: &'a str, lines: &LineStarts, uses: &Uses) -> Run<'a> {
    // Comment lines above the first declaration start after what precedes it (not in a string literal of it)
    let floor = uses.after.map(|after| lines.offset(body, after));
    let items = &uses.items;
    let mut stuck = None;
    let mut units: Vec<Unit<'a>> = Vec::new();
    let mut starts = Vec::new();
    let mut previous_end: Option<usize> = None;
    for item in items {
        let span = item.span();
        let (start, end) = (
            lines.offset(body, span.start()),
            lines.offset(body, span.end()),
        );
        let text = &body[start..end];
        if !body[line_start(body, start)..start].trim().is_empty() {
            stuck.get_or_insert("other code shares a line with a declaration");
        }
        // A comment after the declaration on its line belongs to it
        let after = &body[end..line_end(body, end)];
        let mut unit_end = end;
        let mut comments = text.contains("//") || text.contains("/*");
        if is_comment_line(after) {
            unit_end = end + after.trim_end().len();
            comments = true;
        } else if !after.trim().is_empty() {
            stuck.get_or_insert("other code shares a line with a declaration");
        }
        // Whole comment lines right above it (without a blank line between) belong to it
        let mut unit_start = start;
        let mut line = line_start(body, start);
        while line > 0 {
            let above = line_start(body, line - 1);
            if previous_end.or(floor).is_some_and(|end| above < end) {
                break;
            }
            let text = &body[above..line_end(body, above)];
            if !is_comment_line(text) {
                // The end of a comment of several lines right above the first declaration: it may belong to it
                if previous_end.is_none() && text.trim_end().ends_with("*/") {
                    stuck.get_or_insert(
                        "a comment of several lines is right above the declarations",
                    );
                }
                break;
            }
            unit_start = above + (text.len() - text.trim_start().len());
            comments = true;
            line = above;
        }
        // A comment at the top of the file (a license, a header) right above the first declaration may be the
        // file's
        if previous_end.is_none() && unit_start < start && body[..unit_start].trim().is_empty() {
            stuck.get_or_insert("a comment at the top of the file is right above the declarations");
        }
        let blank_before = match previous_end {
            Some(previous) => {
                let gap = &body[previous..unit_start];
                if !gap.trim().is_empty() {
                    stuck.get_or_insert("a comment between declarations belongs to neither");
                }
                gap.matches('\n').count() > 1
            }
            None => false,
        };
        units.push(Unit {
            text: &body[unit_start..unit_end],
            line: span.start().line,
            visibility: visibility(&item.vis),
            leading_colon: item.leading_colon.is_some(),
            leaves: leaves_of(item),
            verbatim: comments || !item.attrs.is_empty(),
            blank_before,
        });
        starts.push(unit_start);
        previous_end = Some(unit_end);
    }
    let start = starts[0];
    let indent = &body[line_start(body, start)..start];
    if !indent.trim().is_empty() {
        stuck.get_or_insert("other code shares a line with a declaration");
    }
    Run {
        start,
        end: previous_end.expect("a run has a declaration"),
        units,
        stuck,
        indent,
    }
}

/// A visibility as rustfmt writes it (`pub(in crate)` is `pub(crate)`), followed by a space
fn visibility(visibility: &syn::Visibility) -> String {
    match visibility {
        syn::Visibility::Inherited => String::new(),
        syn::Visibility::Public(_) => "pub ".into(),
        syn::Visibility::Restricted(restricted) => {
            let path: Vec<String> = restricted
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            match path.join("::") {
                path if matches!(path.as_str(), "crate" | "self" | "super") => {
                    format!("pub({path}) ")
                }
                path => format!("pub(in {path}) "),
            }
        }
    }
}

// ---- Checking and rewriting a run ----

struct Checked {
    findings: Vec<Finding>,
    /// The run as it should be, when it differs and can be rewritten
    replacement: Option<String>,
}

fn check(
    body: &str,
    run: &Run,
    config: &Config,
    crates: &Crates,
    scope: &Scope,
    newline: &str,
) -> Checked {
    let mut findings = Vec::new();
    let mut fixable = true;
    let category_of =
        |unit: &Unit, leaf: &Leaf| scope.category(&unraw(&leaf.root()), unit.leading_colon, crates);
    let group_of = |unit: &Unit, leaf: &Leaf| {
        category_of(unit, leaf).and_then(|category| config.group_of(&unraw(&leaf.root()), category))
    };

    // The group of each declaration (of its first import); a declaration across groups is one finding
    let mut groups: Vec<Option<usize>> = Vec::new();
    for unit in &run.units {
        if unit.leaves.is_empty() {
            findings.push(Finding {
                line: unit.line,
                message: "this declaration imports nothing".into(),
            });
            fixable &= !unit.verbatim;
            groups.push(None);
            continue;
        }
        let of: Vec<_> = unit
            .leaves
            .iter()
            .map(|leaf| group_of(unit, leaf))
            .collect();
        if let Some(leaf) = unit
            .leaves
            .iter()
            .find(|leaf| category_of(unit, leaf).is_none())
        {
            findings.push(Finding {
                line: unit.line,
                message: format!(
                    "cannot tell whether `{}` is local or comes from a glob import of another crate",
                    leaf.root()
                ),
            });
            fixable = false;
        } else if of.contains(&None) {
            findings.push(Finding {
                line: unit.line,
                message: "no group matches this declaration".into(),
            });
            fixable = false;
        }
        if of.iter().any(|group| *group != of[0]) {
            findings.push(Finding {
                line: unit.line,
                message: "one declaration imports from more than one group".into(),
            });
            // Splitting rewrites the declaration, which a verbatim one or a preserving group does not allow
            fixable &= !unit.verbatim
                && of.iter().all(|group| {
                    group.is_some_and(|g| config.groups[g].granularity != Granularity::Preserve)
                });
        }
        groups.push(of[0]);
    }

    // Blank lines split the run into blocks; each group is one block, a block is one group, and the groups come
    // in the configured order
    let mut blocks: Vec<Vec<usize>> = vec![Vec::new()];
    for (i, unit) in run.units.iter().enumerate() {
        if unit.blank_before {
            blocks.push(Vec::new());
        }
        blocks.last_mut().expect("a block").push(i);
    }
    let mut seen: BTreeMap<usize, usize> = BTreeMap::new();
    let mut previous_group = None;
    for (b, block) in blocks.iter().enumerate() {
        let mut in_block: Vec<usize> = block.iter().filter_map(|&i| groups[i]).collect();
        in_block.sort_unstable();
        in_block.dedup();
        let line = run.units[block[0]].line;
        if in_block.len() > 1 {
            findings.push(Finding {
                line,
                message: format!(
                    "a block mixes groups ({}); separate them with a blank line",
                    in_block
                        .iter()
                        .map(|&g| format!("[{}]", config.describe(g)))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
        for &group in &in_block {
            if seen.get(&group).is_some_and(|&other| other != b) {
                findings.push(Finding {
                    line,
                    message: format!(
                        "the group [{}] is split by a blank line",
                        config.describe(group)
                    ),
                });
            }
            seen.insert(group, b);
        }
        if let [group] = in_block[..] {
            if previous_group.is_some_and(|previous| previous > group) {
                findings.push(Finding {
                    line,
                    message: format!("the group [{}] comes too late", config.describe(group)),
                });
            }
            previous_group = Some(group);
        }
    }

    // Granularity within each group
    for (g, group) in config.groups.iter().enumerate() {
        let tops = top_modules(run, g, &group_of);
        let mut keys: BTreeMap<Key, usize> = BTreeMap::new();
        for (unit, _) in run
            .units
            .iter()
            .zip(&groups)
            .filter(|(unit, group)| **group == Some(g) && !unit.verbatim)
        {
            let own: HashSet<Key> = unit
                .leaves
                .iter()
                .filter_map(|leaf| key(group.granularity, unit, leaf, &tops))
                .collect();
            if own.len() > 1 {
                findings.push(Finding {
                    line: unit.line,
                    message: format!(
                        "this declaration imports from more than one {}; write one declaration each",
                        group.granularity.unit()
                    ),
                });
            }
            for key in own {
                match keys.get(&key) {
                    Some(&line) => findings.push(Finding {
                        line: unit.line,
                        message: format!(
                            "{} is split across declarations (also on line {line}); merge them into one",
                            key.describe()
                        ),
                    }),
                    None => {
                        keys.insert(key, unit.line);
                    }
                }
            }
        }
    }

    if findings.is_empty() || !fixable {
        return Checked {
            findings,
            replacement: None,
        };
    }
    if let Some(reason) = run.stuck {
        findings.push(Finding {
            line: run.units[0].line,
            message: format!("not rewritten: {reason}"),
        });
        return Checked {
            findings,
            replacement: None,
        };
    }
    let replacement = render(
        run,
        config,
        &groups,
        &|unit, leaf| group_of(unit, leaf),
        newline,
    );
    let before = comments(&body[run.start..run.end]);
    if comments(&replacement) != before {
        findings.push(Finding {
            line: run.units[0].line,
            message: "not rewritten: the rewrite would lose a comment (a bug in group-uses)".into(),
        });
        return Checked {
            findings,
            replacement: None,
        };
    }
    Checked {
        findings,
        replacement: Some(replacement),
    }
}

/// What declarations of a group are merged by: the visibility, a leading `::`, and the granularity's unit
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Key {
    visibility: String,
    leading_colon: bool,
    unit: KeyUnit,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum KeyUnit {
    Crate(String),
    Module(Vec<String>),
    Item(Leaf),
    One,
}

impl Key {
    /// What the key is, in messages
    fn describe(&self) -> String {
        match &self.unit {
            KeyUnit::Crate(root) => format!("`{root}`"),
            KeyUnit::Module(path) => format!("`{}`", path.join("::")),
            KeyUnit::Item(leaf) => {
                let item = match &leaf.item {
                    Item::Name(name, None) => name.clone(),
                    Item::Name(name, Some(rename)) => format!("{name} as {rename}"),
                    Item::Glob => "*".into(),
                };
                let path: Vec<&str> = leaf
                    .path
                    .iter()
                    .map(String::as_str)
                    .chain([item.as_str()])
                    .collect();
                format!("`{}`", path.join("::"))
            }
            KeyUnit::One => "the group".into(),
        }
    }
}

/// The key of a leaf of a group; `tops` are the crates' modules the group imports from
fn key(
    granularity: Granularity,
    unit: &Unit,
    leaf: &Leaf,
    tops: &HashSet<Vec<String>>,
) -> Option<Key> {
    let key_unit = match granularity {
        Granularity::Preserve => return None,
        Granularity::Crate => KeyUnit::Crate(leaf.root()),
        Granularity::TopModule => KeyUnit::Module(leaf.top_module(tops)),
        Granularity::Module => KeyUnit::Module(leaf.module()),
        Granularity::Item => KeyUnit::Item(leaf.clone()),
        Granularity::One => KeyUnit::One,
    };
    Some(Key {
        visibility: unit.visibility.clone(),
        leading_colon: unit.leading_colon,
        unit: key_unit,
    })
}

/// The crates' modules (`std::collections`) that the declarations of a group import from
fn top_modules(
    run: &Run,
    g: usize,
    group_of: &dyn Fn(&Unit, &Leaf) -> Option<usize>,
) -> HashSet<Vec<String>> {
    run.units
        .iter()
        .filter(|unit| !unit.verbatim)
        .flat_map(|unit| {
            unit.leaves
                .iter()
                .filter(move |leaf| group_of(unit, leaf) == Some(g))
        })
        .filter(|leaf| leaf.path.len() >= 2)
        .map(|leaf| leaf.path[..2].to_vec())
        .collect()
}

/// The run laid out by the config: each group in order, separated by a blank line
///
/// `groups` is the group of each declaration (of its first import); `group_of` places each import of a
/// declaration that is rewritten. Declarations that import nothing are dropped.
fn render(
    run: &Run,
    config: &Config,
    groups: &[Option<usize>],
    group_of: &dyn Fn(&Unit, &Leaf) -> Option<usize>,
    newline: &str,
) -> String {
    let mut blocks: Vec<Vec<String>> = Vec::new();
    for (g, group) in config.groups.iter().enumerate() {
        let tops = top_modules(run, g, group_of);
        let mut lines = Vec::new();
        let mut merged: BTreeMap<Key, Vec<Leaf>> = BTreeMap::new();
        let mut order: Vec<Key> = Vec::new();
        for (unit, first) in run.units.iter().zip(groups) {
            if unit.verbatim || group.granularity == Granularity::Preserve {
                if *first == Some(g) {
                    lines.push(unit.text.to_owned());
                }
                continue;
            }
            for leaf in unit
                .leaves
                .iter()
                .filter(|leaf| group_of(unit, leaf) == Some(g))
            {
                let key = key(group.granularity, unit, leaf, &tops).expect("not preserve");
                if !merged.contains_key(&key) {
                    order.push(key.clone());
                }
                merged.entry(key).or_default().push(leaf.clone());
            }
        }
        for key in order {
            lines.push(statement(&key, &merged[&key]));
        }
        if !lines.is_empty() {
            blocks.push(lines);
        }
    }
    let separator = format!("{newline}{}", run.indent);
    blocks
        .into_iter()
        .map(|lines| lines.join(&separator))
        .collect::<Vec<_>>()
        .join(&format!("{newline}{separator}"))
}

/// A trie of the leaves of one declaration
#[derive(Default)]
struct Node {
    children: BTreeMap<String, Node>,
    items: Vec<Item>,
}

fn statement(key: &Key, leaves: &[Leaf]) -> String {
    let mut root = Node::default();
    for leaf in leaves {
        let mut node = &mut root;
        for segment in &leaf.path {
            node = node.children.entry(segment.clone()).or_default();
        }
        if !node.items.contains(&leaf.item) {
            node.items.push(leaf.item.clone());
        }
    }
    let entries = entries(&root);
    let tree = match &entries[..] {
        [entry] => entry.clone(),
        entries => format!("{{{}}}", entries.join(", ")),
    };
    let colon = if key.leading_colon { "::" } else { "" };
    format!("{}use {colon}{tree};", key.visibility)
}

/// The use trees of a node, relative to it: its own items, then its children (`b` and `b::B` are `b, b::B`,
/// as rustfmt writes them). `self` stays in braces (`b::{self}`)
fn entries(node: &Node) -> Vec<String> {
    let mut out: Vec<String> = node
        .items
        .iter()
        .map(|item| match item {
            Item::Name(name, None) => name.clone(),
            Item::Name(name, Some(rename)) => format!("{name} as {rename}"),
            Item::Glob => "*".into(),
        })
        .collect();
    for (segment, child) in &node.children {
        let inner = entries(child);
        out.push(match &inner[..] {
            [entry] if entry != "self" && !entry.starts_with("self as ") => {
                format!("{segment}::{entry}")
            }
            inner => format!("{segment}::{{{}}}", inner.join(", ")),
        });
    }
    out
}

// ---- Verifying a rewrite ----

/// The comments in a run's text, which has no string literals
fn comments(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("/") {
        let tail = &rest[i..];
        if tail.starts_with("//") {
            let end = tail.find('\n').unwrap_or(tail.len());
            found.push(tail[..end].trim_end().to_owned());
            rest = &tail[end..];
        } else if tail.starts_with("/*") {
            let end = tail.find("*/").map_or(tail.len(), |e| e + 2);
            found.push(tail[..end].to_owned());
            rest = &tail[end..];
        } else {
            rest = &tail[1..];
        }
    }
    found.sort();
    found
}

/// Checks that `fixed` parses, has the same code as `original` but for its `use` declarations, and imports the
/// same paths in each scope
fn verify(original: &syn::File, fixed: &str) -> Result<(), &'static str> {
    let fixed = syn::parse_file(fixed).map_err(|_| "not parse")?;
    if skeleton(original) != skeleton(&fixed) {
        return Err("change code other than the use declarations");
    }
    if imports(original) != imports(&fixed) {
        return Err("change what is imported");
    }
    Ok(())
}

/// The code without its `use` declarations
fn skeleton(file: &syn::File) -> String {
    struct Strip;
    impl VisitMut for Strip {
        fn visit_file_mut(&mut self, file: &mut syn::File) {
            file.items.retain(|item| !matches!(item, syn::Item::Use(_)));
            syn::visit_mut::visit_file_mut(self, file);
        }

        fn visit_item_mod_mut(&mut self, module: &mut syn::ItemMod) {
            if let Some((_, items)) = &mut module.content {
                items.retain(|item| !matches!(item, syn::Item::Use(_)));
            }
            syn::visit_mut::visit_item_mod_mut(self, module);
        }

        fn visit_block_mut(&mut self, block: &mut syn::Block) {
            block
                .stmts
                .retain(|stmt| !matches!(stmt, syn::Stmt::Item(syn::Item::Use(_))));
            syn::visit_mut::visit_block_mut(self, block);
        }
    }
    let mut file = file.clone();
    Strip.visit_file_mut(&mut file);
    file.to_token_stream().to_string()
}

/// The imports of each scope, in the order the scopes are visited
fn imports(file: &syn::File) -> Vec<Vec<String>> {
    #[derive(Default)]
    struct Collect(Vec<Vec<String>>);
    impl Collect {
        fn scope<'a>(&mut self, items: impl Iterator<Item = &'a syn::Item>) {
            let mut imports: Vec<String> = items
                .filter_map(|item| match item {
                    syn::Item::Use(item) => Some(item),
                    _ => None,
                })
                .flat_map(|item| {
                    let attributes: String = item
                        .attrs
                        .iter()
                        .map(|attribute| attribute.to_token_stream().to_string())
                        .collect();
                    let prefix = format!(
                        "{attributes} {} {}",
                        visibility(&item.vis),
                        item.leading_colon.is_some()
                    );
                    leaves_of(item)
                        .into_iter()
                        .map(move |leaf| format!("{prefix} {leaf:?}"))
                })
                .collect();
            imports.sort();
            imports.dedup();
            self.0.push(imports);
        }
    }
    impl<'ast> Visit<'ast> for Collect {
        fn visit_file(&mut self, file: &'ast syn::File) {
            self.scope(file.items.iter());
            syn::visit::visit_file(self, file);
        }

        fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
            if let Some((_, items)) = &module.content {
                self.scope(items.iter());
            }
            syn::visit::visit_item_mod(self, module);
        }

        fn visit_block(&mut self, block: &'ast syn::Block) {
            self.scope(block.stmts.iter().filter_map(|stmt| match stmt {
                syn::Stmt::Item(item) => Some(item),
                _ => None,
            }));
            syn::visit::visit_block(self, block);
        }
    }
    let mut collect = Collect::default();
    collect.visit_file(file);
    collect.0
}

#[cfg(test)]
mod tests;
