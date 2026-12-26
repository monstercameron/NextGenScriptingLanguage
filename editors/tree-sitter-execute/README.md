# tree-sitter-execute

Tree-sitter grammar and editor queries for [Execute](../../README.md) `.program` files
(workflows, streams, screens, and graphs), aligned with [docs/grammar.md](../../docs/grammar.md)
and the VS Code TextMate scope `source.execute`.

## Layout

- `grammar.js` — Tree-sitter grammar covering Execute headers, declarations,
  pipelines, control flow, exceptions, lifecycle handlers, triggers, streams,
  screens, graphs, raw triple-quoted strings, lists, records, and literals.
- `package.json` — Tree-sitter metadata registering `.program` files and
  `queries/{highlights,indents,folds}.scm` for editors such as Neovim, Helix,
  and Zed.
- `queries/highlights.scm` — Syntax highlighting queries.
- `queries/indents.scm` — Block indentation queries.
- `queries/folds.scm` — Folding queries for blocks, raw strings, lists, and
  records.
- `corpus/basic.txt` — Corpus test cases exercising the grammar.

## Running with tree-sitter CLI

Generate the parser and run the corpus tests from a temporary build directory
so generated C sources stay out of the repository until packaged:

```sh
tree-sitter generate
mkdir -p test/corpus && cp corpus/basic.txt test/corpus/basic.txt
tree-sitter test
```

## Notes

- Indentation is handled by `queries/indents.scm` rather than an external C
  scanner so the grammar stays portable and easy to inspect.
- Generated parser artifacts (`src/`, `bindings/`, `Cargo.toml`, `etc.`) are
  intentionally omitted from this directory until the parser is promoted to an
  upstream `nvim-treesitter` or crates/npm package release.
- For GitHub Linguist registration, see [editors/linguist/languages.yml](../linguist/languages.yml).
