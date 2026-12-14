# Syntax highlighting assets (Story 21.15)

`curated.packdump` is the grammar set the transcript uses to highlight fenced code. It holds
only the grammars named in `syntax.rs` (`LANGUAGES` plus `DEPENDENCY_SCOPES`): Rust, Python,
JavaScript (also used for TypeScript), JSON, TOML, YAML, Bash, Markdown, HTML, CSS, C, C++, Go
and Diff, with the few grammars those embed (a JavaScript regular-expression grammar and the
shell and builtin-command grammars). No colour themes are bundled: colours come from rustain's
own theme.

## Provenance and licences

* **Grammars other than TOML** are cut, unmodified apart from removing patterns that embed
  grammars outside the list, from the default syntax set that the `syntect` crate (version 5.3.0,
  MIT, Copyright (c) 2017 Tristan Hume, Keith Hall, Google Inc and other contributors) ships in
  its `assets/default_newlines.packdump`. That set is a snapshot of the Sublime Text `Packages`
  repository (<https://github.com/sublimehq/Packages>). Its top-level `LICENSE` reads:

  > If not otherwise specified (see below), files in this repository fall under the following
  > license: Permission to copy, use, modify, sell and distribute this software is granted. This
  > software is provided "as is" without express or implied warranty, and with no claim as to its
  > suitability for any purpose. An exception is made for files in readable text which contain
  > their own license information, or files where an accompanying file exists (in the same
  > directory) with a "-license" suffix added to the base-name name of the original file, and an
  > extension of txt, html, or similar.

  In the upstream repository the only grammar package with a licence file of its own is
  `Rust/` (`Rust/LICENSE.txt`, the MIT licence: permission to use, copy, modify, merge, publish,
  distribute, sublicense and sell copies, provided the licence notice is kept, with the usual
  "AS IS" warranty disclaimer; the file carries no copyright line). The other curated grammars
  fall under the repository licence quoted above (checked against the upstream file listing,
  not against the older snapshot syntect bundles).
* **`toml.sublime-syntax`** is original work for this repository and carries rustain's licence.
* `syntect` itself (the engine, linked with its pure-Rust `fancy-regex` backend) is MIT.

## Regenerating

`curated.packdump` is a build input checked in as a binary. To regenerate it after changing the
list in `syntax.rs` or `toml.sublime-syntax`:

```sh
cargo test --offline --locked regenerate_curated_syntax_dump -- --ignored
```

The ordinary test `curated_dump_holds_exactly_the_listed_grammars` fails if the dump and the list
disagree.
