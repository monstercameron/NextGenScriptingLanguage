//! Issue #431: the desktop and server recipe book in docs/recipes must contain at least
//! 25 runnable recipes, every recipe file and markdown `program` block must parse, pass
//! static diagnostics with zero errors, and pass `runtime::validate` against bundled manifests.

use flow::diagnostics::{analyze_source, DiagnosticSeverity};
use flow::manifest::Registry;
use std::fs;
use std::path::PathBuf;

fn repo_path(parts: &[&str]) -> PathBuf {
    parts
        .iter()
        .fold(PathBuf::from(env!("CARGO_MANIFEST_DIR")), |path, part| {
            path.join(part)
        })
}

fn bundled_registry() -> Registry {
    Registry::load(&repo_path(&["manifests"])).expect("load bundled manifests")
}

fn recipe_paths() -> Vec<PathBuf> {
    let directory = repo_path(&["docs", "recipes"]);
    let mut paths: Vec<PathBuf> = fs::read_dir(&directory)
        .expect("read docs/recipes")
        .map(|entry| entry.expect("read recipe directory entry").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("program"))
        .collect();
    paths.sort();
    paths
}

fn markdown_paths() -> Vec<PathBuf> {
    let directory = repo_path(&["docs", "recipes"]);
    let mut paths: Vec<PathBuf> = fs::read_dir(&directory)
        .expect("read docs/recipes")
        .map(|entry| entry.expect("read recipe directory entry").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
        .collect();
    paths.sort();
    paths
}

fn extract_program_blocks(markdown: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut in_program = false;
    let mut start_line = 0;
    let mut lines = Vec::new();

    for (index, line) in markdown.lines().enumerate() {
        let trimmed = line.trim_start();
        if !in_program {
            if trimmed == "```program" {
                in_program = true;
                start_line = index + 2;
                lines.clear();
            }
        } else if trimmed == "```" {
            blocks.push((start_line, lines.join("\n")));
            in_program = false;
        } else {
            lines.push(line);
        }
    }

    assert!(!in_program, "unterminated ```program block in markdown");
    blocks
}

fn check_recipe_source(label: &str, source: &str, registry: &Registry) {
    let program = flow::parser::parse(source)
        .unwrap_or_else(|error| panic!("{label} does not parse: {error:?}"));

    let errors: Vec<_> = analyze_source(source, registry)
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "{label} reported static diagnostic errors: {errors:#?}"
    );

    if let Err(error) = flow::runtime::validate(&program, registry) {
        panic!("{label} failed runtime::validate: {error:#}");
    }
}

#[test]
fn every_recipe_parses_and_validates() {
    let paths = recipe_paths();
    assert!(
        paths.len() >= 25,
        "expected at least 25 recipes, found {}",
        paths.len()
    );
    let registry = bundled_registry();
    for path in &paths {
        let source = fs::read_to_string(path).expect("read recipe");
        check_recipe_source(&path.display().to_string(), &source, &registry);
    }
}

#[test]
fn every_markdown_program_block_parses_and_validates() {
    let registry = bundled_registry();
    let mut block_count = 0;
    for path in markdown_paths() {
        let markdown = fs::read_to_string(&path).expect("read recipe markdown");
        for (line, source) in extract_program_blocks(&markdown) {
            block_count += 1;
            let label = format!("{}:{line}", path.display());
            check_recipe_source(&label, &source, &registry);
        }
    }
    assert!(
        block_count >= 25,
        "expected at least 25 ```program blocks in docs/recipes/*.md, found {block_count}"
    );
}

#[test]
fn recipes_readme_links_every_recipe() {
    let index = fs::read_to_string(repo_path(&["docs", "recipes", "README.md"]))
        .expect("read docs/recipes/README.md");
    for path in recipe_paths() {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("recipe file name");
        assert!(
            index.contains(name),
            "docs/recipes/README.md does not link {name}"
        );
    }
}
