//! How `use` declarations are grouped and merged (`[workspace.metadata.group-uses]` or
//! `[package.metadata.group-uses]` in `Cargo.toml`)

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The groups, in order, separated by a blank line. A declaration belongs to the first group that names
    /// its crate, otherwise to the first group whose category matches
    pub groups: Vec<Group>,
}

/// rustfmt's `group_imports = "StdExternalCrate"`: `std`, other crates (the workspace's too, as no group names
/// `workspace`), then the current crate, each as written
impl Default for Config {
    fn default() -> Self {
        Self {
            groups: ["std", "external", "crate"]
                .map(|category| Group {
                    matchers: vec![category.into()],
                    granularity: Granularity::Preserve,
                })
                .into(),
        }
    }
}

impl Config {
    /// Rejects matchers that name nothing: empty ones, and crate names (or prefixes) that are no crate of the
    /// project (`is_crate`), which are most likely typos
    pub fn validate(&self, is_crate: impl Fn(&str) -> bool) -> Result<(), String> {
        for group in &self.groups {
            for matcher in &group.matchers {
                if matcher.is_empty() || matcher == "*" {
                    return Err(format!("invalid matcher {matcher:?}"));
                }
                if !is_category(matcher) && !is_crate(matcher) {
                    return Err(format!(
                        "the matcher {matcher:?} matches no crate of the project"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Whether a crate name matches a matcher that names crates (not a category)
    pub fn names(matcher: &str, root: &str) -> bool {
        match matcher.strip_suffix('*') {
            Some(prefix) => !is_category(matcher) && root.starts_with(prefix),
            None => !is_category(matcher) && matcher == root,
        }
    }

    /// The index of the group of a path whose root is `root`. Crate names match only other crates: a local
    /// module or `crate` is never a crate's name
    pub fn group_of(&self, root: &str, category: Category) -> Option<usize> {
        let named = match category {
            Category::Std | Category::External | Category::Workspace => {
                self.groups.iter().position(|group| {
                    group
                        .matchers
                        .iter()
                        .any(|matcher| Self::names(matcher, root))
                })
            }
            Category::Crate => None,
        };
        let by_category = |name: &str| {
            self.groups
                .iter()
                .position(|group| group.matchers.iter().any(|matcher| matcher == name))
        };
        named.or_else(|| match category {
            Category::Std => by_category("std"),
            Category::External => by_category("external"),
            // As rustfmt does, the workspace's crates are external unless a group names them
            Category::Workspace => by_category("workspace").or_else(|| by_category("external")),
            Category::Crate => by_category("crate"),
        })
    }

    pub fn describe(&self, group: usize) -> String {
        self.groups[group].matchers.join(", ")
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    /// Categories (`std`, `external`, `workspace`, `crate`), crate names, or crate name prefixes (`acme_*`)
    #[serde(rename = "match")]
    pub matchers: Vec<String>,
    #[serde(default)]
    pub granularity: Granularity,
}

/// How the declarations of a group are merged; the names follow rustfmt's `imports_granularity`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Granularity {
    /// As written
    #[default]
    Preserve,
    /// One declaration per crate
    Crate,
    /// One declaration per module of a crate (`std::collections`), with its submodules in it; not in rustfmt
    TopModule,
    /// One declaration per module
    Module,
    /// One declaration per imported item
    Item,
    /// One declaration for the whole group
    One,
}

impl Granularity {
    /// What one declaration is for, in messages
    pub fn unit(self) -> &'static str {
        match self {
            Self::Preserve => "declaration",
            Self::Crate => "crate",
            Self::TopModule => "top-level module",
            Self::Module => "module",
            Self::Item => "item",
            Self::One => "group",
        }
    }
}

/// What the root of a path is; in the order of rustfmt's `StdExternalCrate`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// `std`, `core`, `alloc`
    Std,
    External,
    /// A crate of the same workspace (an external crate to rustfmt)
    Workspace,
    /// `crate`, `self`, `super`, or an item of the same scope (a local module, an enum, ...)
    Crate,
}

fn is_category(matcher: &str) -> bool {
    matches!(matcher, "std" | "external" | "workspace" | "crate")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_crate_wins_over_a_category() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "groups": [
                { "match": ["crate", "workspace", "acme_*"], "granularity": "crate" },
                { "match": ["std"], "granularity": "module" },
                { "match": ["external"] },
            ]
        }))
        .unwrap();
        assert_eq!(config.group_of("acme_core", Category::External), Some(0));
        assert_eq!(config.group_of("chrono", Category::External), Some(2));
        assert_eq!(config.group_of("std", Category::Std), Some(1));
        assert_eq!(config.groups[2].granularity, Granularity::Preserve);
    }

    #[test]
    fn a_local_name_like_a_named_crate_is_still_the_crate() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "groups": [{ "match": ["std", "chrono"] }, { "match": ["crate"] }]
        }))
        .unwrap();
        assert_eq!(config.group_of("chrono", Category::External), Some(0));
        assert_eq!(config.group_of("chrono", Category::Crate), Some(1));
    }

    #[test]
    fn a_config_without_groups_is_the_default() {
        let config: Config = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(config.groups.len(), 3);
        let config: Config = serde_json::from_value(serde_json::json!({
            "groups": [{ "match": ["std"], "granularity": "top-module" }]
        }))
        .unwrap();
        assert_eq!(config.groups[0].granularity, Granularity::TopModule);
    }

    #[test]
    fn a_matcher_that_names_no_crate_is_rejected() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "groups": [{ "match": ["std", "acme_*"] }, { "match": ["chrnoo"] }]
        }))
        .unwrap();
        assert_eq!(
            config.validate(|matcher| ["acme_core", "chrono"]
                .iter()
                .any(|name| Config::names(matcher, name))),
            Err("the matcher \"chrnoo\" matches no crate of the project".into())
        );
    }

    #[test]
    fn the_workspace_is_external_unless_a_group_names_it() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "groups": [{ "match": ["std"] }, { "match": ["external"] }, { "match": ["crate"] }]
        }))
        .unwrap();
        assert_eq!(config.group_of("acme_core", Category::Workspace), Some(1));
    }
}
