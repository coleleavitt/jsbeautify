//! Passes for esbuild and Bun bundle output, which share one runtime helper set.
//!
//! These rewrite the AST. Name extraction for `--project` and splitting a
//! bundle into modules live in [`crate::bun_extract`], which finds the runtime
//! helpers with [`with_bundle_runtime`] from here.

pub mod alphabet;
pub mod cjs_flatten;
pub mod export_renamer;
pub mod local_renamer;
pub mod module_annotator;
pub mod module_handles;
pub mod runtime;
pub mod syntax_normalizer;

pub use cjs_flatten::flatten_top_level_cjs_wrapper;
pub use export_renamer::ExportNameCollector;
pub use module_annotator::annotate_runtime;
pub use module_handles::BunModuleHandleCollector;
pub use runtime::{BunHelper, BunHelperMap, BunRuntimeCollector, BundleRuntime, Bundler, with_bundle_runtime};
pub use syntax_normalizer::BunSyntaxNormalizer;
