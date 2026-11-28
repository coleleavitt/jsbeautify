use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;

use super::{ChunkRegistration, HoistedModule, ModuleFactory, TurbopackChunk};
use crate::ast_deobfuscate::turbopack::shapes::module_ident;

impl TurbopackChunk {
    pub fn modules(&self) -> impl Iterator<Item = &ModuleFactory> {
        self.registrations.iter().flat_map(|r| r.modules.iter())
    }

    #[must_use]
    pub fn module_count(&self) -> usize {
        self.modules().count()
    }

    #[must_use]
    pub fn hoisted_count(&self) -> usize {
        self.modules().map(|m| m.hoisted.len()).sum()
    }

    /// One `(file name, contents)` per module factory, then one comment-only
    /// stub per scope-hoisted module under `hoisted/` and the source part of
    /// each `MERGED MODULE` marker under `merged/`. Each module file is a
    /// chunk registering just that factory, under all of its ids, exactly as
    /// the original chunk did.
    #[must_use]
    pub fn module_files(&self, source: &str) -> Vec<(String, String)> {
        let mut names = BTreeMap::new();
        let mut out = Vec::new();
        let mut stubs = Vec::new();
        for registration in &self.registrations {
            for module in &registration.modules {
                let file = unique_name(&mut names, format!("module_{}.js", module_ident(module.id())));
                out.push((file.clone(), module_file(source, registration, module)));
                for hoisted in &module.hoisted {
                    let stub = unique_name(&mut names, format!("hoisted/module_{}.js", module_ident(&hoisted.id)));
                    stubs.push((stub, hoisted_stub(hoisted, module, &file)));
                }
                for (index, merged) in module.merged.iter().enumerate() {
                    let part = unique_name(&mut names, format!("merged/module_{}.js", module_ident(&merged.ident)));
                    stubs.push((part, merged_part(source, module, index, &file)));
                }
            }
        }
        out.extend(stubs);
        out
    }

    /// Write [`Self::module_files`] under `dir` and return the relative paths.
    ///
    /// # Errors
    /// Returns an error when a directory or file cannot be written.
    pub fn write_modules(&self, source: &str, dir: &Path) -> io::Result<Vec<String>> {
        let files = self.module_files(source);
        for (name, contents) in &files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, contents)?;
        }
        Ok(files.into_iter().map(|(name, _)| name).collect())
    }

    /// The module dependency graph in DOT format.
    #[must_use]
    pub fn dependency_graph(&self) -> String {
        let mut graph = String::from("digraph turbopack_modules {\n  rankdir=LR;\n  node [shape=box];\n\n");
        let loaded: BTreeMap<&str, &str> = self
            .modules()
            .filter_map(|m| Some((m.id(), m.async_loader.as_ref()?.module.as_deref()?)))
            .collect();
        for module in self.modules() {
            for dep in &module.dependencies {
                let _ = writeln!(graph, "  \"{}\" -> \"{}\";", dot_escape(module.id()), dot_escape(dep));
                // `ctx.A(loader)` imports the loader's module once its chunks are loaded.
                if let Some(target) = loaded.get(dep.as_str()) {
                    let _ = writeln!(
                        graph,
                        "  \"{}\" -> \"{}\" [style=dashed, label=\"import()\"];",
                        dot_escape(module.id()),
                        dot_escape(target)
                    );
                }
            }
        }
        graph.push_str("}\n");
        graph
    }
}

fn dot_escape(id: &str) -> String {
    id.replace('\\', "\\\\").replace('"', "\\\"")
}

fn id_literal(id: &str) -> String {
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        id.to_string()
    } else {
        serde_json::to_string(id).unwrap_or_default()
    }
}

fn module_file(source: &str, registration: &ChunkRegistration, module: &ModuleFactory) -> String {
    let mut out = String::new();
    let _ = write!(out, "// Turbopack module {}", module.id());
    if module.ids.len() > 1 {
        let _ = write!(out, " (also registered as {})", module.ids[1..].join(", "));
    }
    out.push('\n');
    if !module.exports.is_empty() {
        let _ = writeln!(out, "// exports: {}", module.exports.join(", "));
    }
    for hoisted in &module.hoisted {
        let _ = writeln!(
            out,
            "// scope-hoisted module {}: {}",
            hoisted.id,
            hoisted.exports.join(", ")
        );
    }
    if !module.dependencies.is_empty() {
        let _ = writeln!(out, "// imports: {}", module.dependencies.join(", "));
    }
    if !module.externals.is_empty() {
        let _ = writeln!(out, "// externals: {}", module.externals.join(", "));
    }
    for reexport in module.reexports.iter().filter(|r| !r.names.is_empty()) {
        let names: Vec<String> = reexport
            .names
            .iter()
            .map(|(exported, imported)| {
                if exported == imported {
                    exported.clone()
                } else {
                    format!("{imported} as {exported}")
                }
            })
            .collect();
        let from = reexport.from.as_deref().unwrap_or("an imported namespace");
        let _ = writeln!(out, "// re-exports from {from}: {}", names.join(", "));
    }
    if !module.context_map.is_empty() {
        let entries: Vec<String> = module
            .context_map
            .iter()
            .map(|(key, id)| format!("{key} -> {id}"))
            .collect();
        let _ = writeln!(out, "// require.context: {}", entries.join(", "));
    }
    if let Some(entry) = &module.edge_entry {
        let _ = writeln!(out, "// edge entry: self._ENTRIES[{}]", id_literal(entry));
    }
    if let Some(loader) = &module.async_loader {
        let chunks: Vec<&str> = loader.chunks.iter().map(|chunk| chunk.path.as_str()).collect();
        let _ = writeln!(
            out,
            "// async loader: loads [{}], then imports {}",
            chunks.join(", "),
            loader.module.as_deref().unwrap_or("nothing")
        );
    }
    if let Some(asset) = &module.asset {
        let _ = writeln!(out, "// asset: {asset}");
    }
    for merged in &module.merged {
        let _ = writeln!(out, "// merged module: {}", merged.ident);
    }
    if module.strict {
        out.push_str("\"use strict\";\n");
    }
    let ids = &module.id_literals;
    let factory = &source[module.range()];
    match &registration.script {
        Some(script) => {
            let _ = writeln!(
                out,
                "{}([{script}, {}, {factory}]);",
                registration.callee,
                ids.join(", ")
            );
        }
        None => {
            let _ = writeln!(out, "{} = [{}, {factory}];", registration.callee, ids.join(", "));
        }
    }
    out
}

fn hoisted_stub(hoisted: &HoistedModule, module: &ModuleFactory, file: &str) -> String {
    format!(
        "// Turbopack module {} is scope-hoisted into module {} ({file}),\n\
         // which declares its exports with __turbopack_context__.s([…], {}).\n\
         // exports: {}\n",
        hoisted.id,
        module.id(),
        id_literal(&hoisted.id),
        hoisted.exports.join(", ")
    )
}

fn merged_part(source: &str, module: &ModuleFactory, index: usize, file: &str) -> String {
    let merged = &module.merged[index];
    let mut out = format!(
        "// Turbopack module {} is scope-hoisted into module {} ({file}).\n",
        merged.ident,
        module.id()
    );
    if let Some(parent) = merged.parent {
        let _ = writeln!(out, "// Inlined into {}.", module.merged[parent].ident);
    }
    let mut pieces: Vec<(usize, String)> = merged
        .own
        .iter()
        .map(|&(start, end)| (start, source[start..end].to_string()))
        .collect();
    pieces.extend(
        module
            .merged
            .iter()
            .filter(|child| child.parent == Some(index))
            .map(|child| (child.start, format!("// (inlined here: {})", child.ident))),
    );
    pieces.sort_by_key(|(start, _)| *start);
    for (_, piece) in pieces {
        out.push_str(piece.trim_end());
        out.push('\n');
    }
    out
}

fn unique_name(names: &mut BTreeMap<String, usize>, name: String) -> String {
    let count = names.entry(name.clone()).or_default();
    *count += 1;
    if *count == 1 {
        return name;
    }
    let suffix = *count;
    name.rsplit_once('.').map_or_else(
        || format!("{name}_{suffix}"),
        |(stem, ext)| format!("{stem}_{suffix}.{ext}"),
    )
}
