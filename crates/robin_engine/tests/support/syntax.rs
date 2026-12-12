//! Parse-once cache over the shared source inventory.
//!
//! Included with `#[path = "support/syntax.rs"] mod syntax;` only by the
//! guardrail binaries that inspect syntax trees, so text-only scanners do not
//! compile an unused parser.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::support::{SourceFile, rust_sources};

/// The parsed syntax tree for `file`, parsed at most once per thread.
///
/// `syn` nodes hold `proc_macro2` spans, which are neither `Send` nor `Sync`,
/// so parsed trees cannot live in the binary-wide `OnceLock` next to the
/// source text; tests that share one tree run their checks on one thread.
pub fn parse(file: &SourceFile) -> Rc<syn::File> {
    thread_local! {
        static TREES: RefCell<HashMap<PathBuf, Rc<syn::File>>> = RefCell::new(HashMap::new());
    }
    TREES.with_borrow_mut(|trees| {
        Rc::clone(trees.entry(file.path.clone()).or_insert_with(|| {
            Rc::new(
                syn::parse_file(&file.text).unwrap_or_else(|error| {
                    panic!("failed to parse {}: {error}", file.path.display())
                }),
            )
        }))
    })
}

/// Files from `files` whose raw text contains at least one of `needles`.
///
/// A token absent from a file's source cannot appear in its syntax tree
/// (`syn` does not macro-expand), so callers that only react to those
/// tokens may skip parsing the rest with identical results. This only
/// narrows the parse; every candidate file is still parsed in full.
pub fn candidates<'a>(files: &'a [SourceFile], needles: &[&str]) -> Vec<&'a SourceFile> {
    files
        .iter()
        .filter(|file| needles.iter().any(|needle| file.text.contains(needle)))
        .collect()
}

/// Parse every candidate in parallel and run `visit` on each tree there.
///
/// `syn` trees cannot cross threads, so each file is parsed and visited on
/// the worker that owns it; results return as owned values. Rayon's indexed
/// parallel iterator collects in input order, so merging per-file results
/// reproduces the sequential walk exactly.
pub fn visit_parallel<T: Send>(
    files: &[&SourceFile],
    visit: impl Fn(&SourceFile, &syn::File) -> T + Sync,
) -> Vec<T> {
    use rayon::prelude::*;
    files
        .par_iter()
        .map(|file| {
            let syntax = syn::parse_file(&file.text)
                .unwrap_or_else(|error| panic!("failed to parse {}: {error}", file.path.display()));
            visit(file, &syntax)
        })
        .collect::<Vec<T>>()
}

/// The parsed syntax tree of the single Rust file at `path`.
pub fn parse_path(path: &Path) -> Rc<syn::File> {
    let files = rust_sources(path);
    let [file] = &files[..] else {
        panic!("{} must name exactly one Rust file", path.display());
    };
    parse(file)
}
