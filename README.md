# cargo-group-uses

Groups and merges Rust `use` declarations the way a project's style asks, where rustfmt's
[`group_imports`](https://rust-lang.github.io/rustfmt/?search=group_imports) and
[`imports_granularity`](https://rust-lang.github.io/rustfmt/?search=imports_granularity) fall short: rustfmt
cannot tell the crates of your workspace from other crates, and applies one granularity to every import.

```sh
cargo group-uses            # check every .rs file of the workspace members; exit 1 on findings
cargo group-uses --fix      # rewrite them
cargo group-uses --fix src/lib.rs src/main.rs
cargo fmt                      # then sort within the groups
```

Without files, it checks the files of every target of the workspace members: each target's root and the files
its `mod` declarations load (also through `#[cfg_attr(..., path = "...")]` and `cfg_if!`), as `cargo fmt`
finds them. Given files that no target loads (fixtures, test cases)
are skipped. A file that does not parse is skipped with a warning.

## Rules

The `use` declarations next to each other (only whitespace and their own comments between; another item or
statement ends a run) form a run. In a run:

- Each group is one block, and blocks are separated by a blank line. A block holds one group.
- The groups come in the configured order.
- Within a group, declarations with the same visibility (`pub use` with `pub use`; `pub(in crate)` is
  `pub(crate)`) are merged by the group's granularity, written as rustfmt does: `x::a` and `x::a::B` are
  `x::{a, a::B}`, and `x::a::{self}` stays as written, since it imports the module `a` only, where `x::a` also
  imports a function or a macro named `a`. A declaration that imports nothing (`use a::{};`) is removed.
- Declarations with attributes or comments are moved as written, never merged. A declaration's comments are
  the whole comment lines right above it and a comment after it on its line; they move with it. An inner doc
  comment (`//!`) documents the module and stays.

A run is reported but not rewritten when a comment belongs to no declaration (a blank line below it), when a
comment of several lines ends right above it, when a comment at the top of the file is right above it (without
a blank line, it may be the file's or the first declaration's), or when other code shares a line with a
declaration. `--fix` writes a file only when the rewritten file parses, has the
same code but for its `use` declarations, imports the same paths in each scope, and keeps every comment.

A path's root decides its category:

- `std`, `core` and `alloc` are `std`.
- `crate`, `self`, `super`, and the library of the file's own package (used from its tests, examples and
  binaries) are `crate`.
- The other workspace members (by their names, or a rename of a dependency on them) are `workspace`; when no
  group names `workspace`, they are `external`, as in rustfmt.
- The dependencies of the workspace members, by the names they are used by (a renamed dependency by its new
  name, `md-5` by its library's name `md5`), and `proc_macro`, `test` are `external`. A path with a leading
  `::` is always a crate.
- A name brought in by `use` or `extern crate` (`use chrono::format;` then `use format::Item;`) is where it
  came from; `extern crate self as name;` is the crate.
- Any other name is in scope locally (a module or an item, declared here or in an enclosing scope), so it is
  `crate`. When a glob import from another crate (`use other::*;`) is in scope, such a name may have come
  from it; it is reported and not rewritten. An inline module sees its parent's names (and globs) only through
  `use super::*;`.

## Configuration

In `Cargo.toml`: `[package.metadata.group-uses]` of the file's package, or else
`[workspace.metadata.group-uses]` (or the root package's). Without any, the groups are rustfmt's
`group_imports = "StdExternalCrate"` (the workspace's crates are external there), each as written:

```toml
[workspace.metadata.group-uses]
groups = [
  { match = ["std"] },
  { match = ["external"] },
  { match = ["crate"] },
]
```

- `match`: categories (`std`, `external`, `workspace`, `crate`), crate names, or crate name prefixes
  (`"acme_*"`). A crate (a dependency or a workspace member) named in a group goes to that group before
  categories are looked at. A name or prefix that matches no crate of the project is an error.
- `granularity`: as rustfmt's `imports_granularity`: `preserve` (default), `crate`, `module`, `item`, `one`;
  and `top-module`, one declaration per module of a crate with its submodules in it
  (`use std::collections::{HashMap, hash_map::RandomState};`, where `module` writes two).

## Running it on commit

With [lefthook](https://lefthook.dev):

```yaml
pre-commit:
  commands:
    group-uses:
      glob: "*.rs"
      run: cargo group-uses --fix {staged_files} && cargo fmt -- {staged_files}
      stage_fixed: true
```

## Installing

`cargo install cargo-group-uses`, or download a binary from the
[releases](https://github.com/suzak/cargo-group-uses/releases) and put it on `PATH` (as `cargo-group-uses`, so that
`cargo group-uses` finds it).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your
option.
