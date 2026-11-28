use std::collections::BTreeSet;
use std::path::{Component, Path};

use rustc_hash::{FxHashMap, FxHashSet};

use super::NameSource;
use super::files::{IndexedFile, strip_bun_root};
use crate::ast_deobfuscate::BunHelper;
use crate::ast_deobfuscate::bun::export_renamer::names::{is_reserved_word, is_valid_identifier};
use crate::ast_deobfuscate::default_export::is_minified;
use crate::ast_deobfuscate::project::facts::{ImportKind, LocalName};

/// The binding an import or export resolves to: a local of some file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Origin {
    pub(super) file: usize,
    pub(super) local: String,
}

/// Resolved module links between the indexed files.
pub(super) struct Graph<'f> {
    files: &'f [IndexedFile],
    by_path: FxHashMap<&'f str, usize>,
    /// Files whose exports anything may read: namespace or dynamic imports,
    /// `export *`.
    opaque: FxHashSet<usize>,
    /// `(file, export name)` imported by name somewhere.
    imported: FxHashSet<(usize, String)>,
    idents: Vec<String>,
    /// Files whose name says nothing once its content hash is dropped
    /// (`chunk-1a2b3c4d.js`, or a name two files share).
    hashed_names: Vec<bool>,
    /// Informative names other files re-export a binding under.
    aliases: FxHashMap<Origin, BTreeSet<String>>,
}

impl<'f> Graph<'f> {
    pub(super) fn new(files: &'f [IndexedFile]) -> Self {
        let by_path = files.iter().enumerate().map(|(i, f)| (f.path.as_str(), i)).collect();
        let mut graph = Self {
            files,
            by_path,
            opaque: FxHashSet::default(),
            imported: FxHashSet::default(),
            idents: file_idents(files),
            hashed_names: Vec::new(),
            aliases: FxHashMap::default(),
        };
        for (file, indexed) in files.iter().enumerate() {
            for import in &indexed.facts.imports {
                let Some(target) = graph.resolve(file, &import.source) else {
                    continue;
                };
                match &import.kind {
                    ImportKind::Named { imported, .. } | ImportKind::ReExport { imported, .. } => {
                        graph.imported.insert((target, imported.clone()));
                    }
                    ImportKind::Namespace { .. } | ImportKind::Dynamic | ImportKind::ReExportAll { .. } => {
                        graph.opaque.insert(target);
                    }
                    ImportKind::SideEffect => {}
                }
            }
        }
        // Before `collect_aliases`, which asks `is_informative_export`.
        graph.hashed_names = files
            .iter()
            .zip(&graph.idents)
            .map(|(f, ident)| ident == "chunk" || *ident != file_ident(&f.path, true))
            .collect();
        graph.aliases = graph.collect_aliases();
        graph
    }

    /// `import { a as e } from "./x.js"; export { e as Button }` and
    /// `export { a as Button } from "./x.js"`: `Button` names the binding
    /// behind `./x.js`'s `a`.
    fn collect_aliases(&self) -> FxHashMap<Origin, BTreeSet<String>> {
        let mut aliases: FxHashMap<Origin, BTreeSet<String>> = FxHashMap::default();
        for (file, indexed) in self.files.iter().enumerate() {
            let reexports = indexed
                .facts
                .exports
                .iter()
                .filter_map(|e| Some((self.named_import(file, &e.local)?, &e.exported)));
            let forwarded = indexed.facts.imports.iter().filter_map(|import| match &import.kind {
                ImportKind::ReExport { imported, exported } => {
                    Some(((import.source.as_str(), imported.as_str()), exported))
                }
                _ => None,
            });
            for ((source, imported), exported) in reexports.chain(forwarded) {
                if !self.is_informative_export(file, exported) {
                    continue;
                }
                if let Some(origin) = self
                    .resolve(file, source)
                    .and_then(|target| self.resolve_export(target, imported, 0))
                {
                    aliases.entry(origin).or_default().insert(exported.clone());
                }
            }
        }
        aliases
    }

    /// The file a module specifier of `from` names: a relative specifier, or a
    /// path under a Bun standalone executable's virtual root, which is the
    /// project root.
    pub(super) fn resolve(&self, from: usize, specifier: &str) -> Option<usize> {
        let specifier = specifier.split(['?', '#']).next()?;
        let (mut parts, specifier) = if let Some(rooted) = strip_bun_root(specifier) {
            (Vec::new(), rooted)
        } else if specifier.starts_with("./") || specifier.starts_with("../") {
            let mut parts: Vec<&str> = self.files[from].path.split('/').collect();
            parts.pop();
            (parts, specifier)
        } else {
            return None;
        };
        for component in Path::new(specifier).components() {
            match component {
                Component::ParentDir => {
                    parts.pop()?;
                }
                Component::Normal(part) => parts.push(part.to_str()?),
                _ => {}
            }
        }
        let path = parts.join("/");
        [
            path.clone(),
            format!("{path}.js"),
            format!("{path}.mjs"),
            format!("{path}/index.js"),
        ]
        .iter()
        .find_map(|candidate| self.by_path.get(candidate.as_str()).copied())
    }

    fn named_import<'s>(&'s self, file: usize, local: &str) -> Option<(&'s str, &'s str)> {
        self.files[file]
            .facts
            .imports
            .iter()
            .find_map(|import| match &import.kind {
                ImportKind::Named { imported, local: l } if l == local => {
                    Some((import.source.as_str(), imported.as_str()))
                }
                _ => None,
            })
    }

    fn is_namespace_import(&self, file: usize, local: &str) -> bool {
        self.files[file]
            .facts
            .imports
            .iter()
            .any(|import| matches!(&import.kind, ImportKind::Namespace { local: l } if l == local))
    }

    /// The local binding export `name` of `file` resolves to.
    pub(super) fn resolve_export(&self, file: usize, name: &str, depth: usize) -> Option<Origin> {
        if depth > 32 {
            return None;
        }
        let facts = &self.files[file].facts;
        if let Some(export) = facts.exports.iter().find(|export| export.exported == name) {
            if let Some((source, imported)) = self.named_import(file, &export.local) {
                return self.resolve_export(self.resolve(file, source)?, imported, depth + 1);
            }
            if self.is_namespace_import(file, &export.local) {
                return None;
            }
            return Some(Origin {
                file,
                local: export.local.clone(),
            });
        }
        for import in &facts.imports {
            if let ImportKind::ReExport { imported, exported } = &import.kind
                && exported == name
            {
                return self.resolve_export(self.resolve(file, &import.source)?, imported, depth + 1);
            }
        }
        if name == "default" {
            return None;
        }
        facts.imports.iter().find_map(|import| match &import.kind {
            ImportKind::ReExportAll { exported: None } => {
                self.resolve_export(self.resolve(file, &import.source)?, name, depth + 1)
            }
            _ => None,
        })
    }

    /// Whether `file` exports `name` (directly, re-exported, or via `export *`).
    pub(super) fn has_export(&self, file: usize, name: &str, depth: usize) -> bool {
        let facts = &self.files[file].facts;
        depth <= 32
            && (facts.exports.iter().any(|e| e.exported == name)
                || facts.imports.iter().any(|import| match &import.kind {
                    ImportKind::ReExport { exported, .. }
                    | ImportKind::ReExportAll {
                        exported: Some(exported),
                    } => exported == name,
                    ImportKind::ReExportAll { exported: None } => {
                        name != "default"
                            && self
                                .resolve(file, &import.source)
                                .is_some_and(|target| self.has_export(target, name, depth + 1))
                    }
                    _ => false,
                }))
    }

    /// `import { imported as local } from source` of `file` that are runtime
    /// helpers, by `(source, imported)`.
    pub(super) fn imported_helpers(&self, file: usize) -> FxHashMap<(String, String), BunHelper> {
        self.files[file]
            .facts
            .imports
            .iter()
            .filter_map(|import| {
                let ImportKind::Named { imported, .. } = &import.kind else {
                    return None;
                };
                let origin = self.resolve_export(self.resolve(file, &import.source)?, imported, 0)?;
                let helper = self.local_name(&origin)?.helper.as_deref()?;
                Some((
                    (import.source.clone(), imported.clone()),
                    BunHelper::from_canonical(helper)?,
                ))
            })
            .collect()
    }

    pub(super) fn local_name(&self, origin: &Origin) -> Option<&LocalName> {
        self.files[origin.file].facts.local_names.get(&origin.local)
    }

    /// Nothing in the project can read `name` of `file`: its short name is
    /// public, not a link between chunks.
    pub(super) fn is_public(&self, file: usize, name: &str) -> bool {
        !self.opaque.contains(&file) && !self.imported.contains(&(file, name.to_string()))
    }

    /// Whether export `name` of `file` can name its local. A name of one to
    /// three characters is one only when nothing in the project imports it
    /// and the file's name says something (it is not a content hash): the
    /// short names of a hashed chunk are minified, public or not.
    fn is_informative_export(&self, file: usize, name: &str) -> bool {
        if !is_valid_identifier(name) || is_reserved_word(name) || name == "default" {
            return false;
        }
        // One to three characters is what bundlers give the exports chunks
        // use to reach each other, and every export of a hashed chunk.
        name.chars().count() > 3 || (self.is_public(file, name) && !self.hashed_names[file])
    }

    /// The name of `origin` in every file, without a synthetic fallback.
    fn origin_name(&self, origin: &Origin) -> Option<(String, NameSource)> {
        if let Some(info) = self.local_name(origin) {
            if let Some(helper) = &info.helper {
                return Some((helper.clone(), NameSource::Helper));
            }
            if let Some(name) = info.name.as_ref().filter(|name| !is_generic_default_name(name)) {
                return Some((name.clone(), NameSource::Collector));
            }
        }
        if !is_minified(&origin.local) && !origin.local.starts_with("_0x") {
            return Some((origin.local.clone(), NameSource::Local));
        }
        let mut names: Vec<&str> = self.export_names(origin).collect();
        names.sort_unstable();
        names
            .into_iter()
            .find(|name| self.is_informative_export(origin.file, name))
            .or_else(|| self.aliases.get(origin)?.first().map(String::as_str))
            .map(|name| (name.to_string(), NameSource::ExportName))
    }

    fn export_names<'s>(&'s self, origin: &'s Origin) -> impl Iterator<Item = &'s str> + 's {
        self.files[origin.file]
            .facts
            .exports
            .iter()
            .filter(move |export| export.local == origin.local)
            .map(|export| export.exported.as_str())
    }

    /// [`Self::origin_name`], or else a synthetic name for a minified
    /// binding: `<file>_<export>`, or, when the file name is only a content
    /// hash, the shape of its declaration (`fn_1a2b3c4d`, see
    /// [`crate::ast_deobfuscate::project::shape`]). A hash changes with every
    /// build; the shape stays the same while the code does.
    fn linked_name(&self, origin: &Origin) -> Option<(String, NameSource)> {
        self.origin_name(origin).or_else(|| {
            if !is_minified(&origin.local) {
                return None;
            }
            let shape = self.files[origin.file].facts.shapes.get(&origin.local);
            let name = match shape {
                Some(shape) if self.hashed_names[origin.file] => shape.clone(),
                _ => format!("{}_{}", self.idents[origin.file], self.export_names(origin).min()?),
            };
            is_valid_identifier(&name).then_some((name, NameSource::Synthetic))
        })
    }

    /// The files that see `origin`: its own and every file importing it by name.
    fn importers(&self) -> FxHashMap<Origin, Vec<usize>> {
        let mut importers: FxHashMap<Origin, Vec<usize>> = FxHashMap::default();
        for (file, indexed) in self.files.iter().enumerate() {
            for import in &indexed.facts.imports {
                let ImportKind::Named { imported, .. } = &import.kind else {
                    continue;
                };
                if let Some(origin) = self
                    .resolve(file, &import.source)
                    .and_then(|target| self.resolve_export(target, imported, 0))
                {
                    importers.entry(origin).or_default().push(file);
                }
            }
        }
        importers
    }

    /// The names of the minified locals every file exports, by file and
    /// local: their own name when the file keeps it ([`FileFacts::kept_locals`]),
    /// their [`Self::linked_name`] when another file can read them or the file
    /// is content-hashed (its short export names are minified, so the shape
    /// names the binding), else their [`Self::origin_name`].
    ///
    /// Two bindings that one file sees (its own exports and its imports) never
    /// get one name: the later one, in name, file and local order, gets `$N`.
    /// Each file's own rename would otherwise suffix one of them, and the
    /// importers and the exporter would disagree.
    pub(super) fn export_local_names(&self) -> Vec<FxHashMap<String, (String, NameSource)>> {
        let importers = self.importers();
        // Names taken in each file: its exported locals, the globals it
        // reads, kept names and the unminified names of what it imports.
        let mut taken: Vec<FxHashSet<String>> = self
            .files
            .iter()
            .map(|f| {
                f.facts
                    .exports
                    .iter()
                    .map(|e| e.local.clone())
                    .chain(f.facts.globals.iter().cloned())
                    .collect()
            })
            .collect();
        for (origin, files) in &importers {
            if !is_minified(&origin.local) {
                for &file in files {
                    taken[file].insert(origin.local.clone());
                }
            }
        }
        let mut names = vec![FxHashMap::default(); self.files.len()];
        let mut wanted: Vec<(String, NameSource, Origin)> = Vec::new();
        for (file, indexed) in self.files.iter().enumerate() {
            let facts = &indexed.facts;
            let mut locals: Vec<&str> = facts
                .exports
                .iter()
                .map(|export| export.local.as_str())
                .filter(|local| is_minified(local))
                .filter(|local| self.named_import(file, local).is_none() && !self.is_namespace_import(file, local))
                .collect();
            locals.sort_unstable();
            locals.dedup();
            for local in locals {
                let origin = Origin {
                    file,
                    local: local.to_string(),
                };
                if facts.kept_locals.contains(local) {
                    for &seen in importers.get(&origin).into_iter().flatten() {
                        taken[seen].insert(local.to_string());
                    }
                    names[file].insert(local.to_string(), (local.to_string(), NameSource::Kept));
                    continue;
                }
                let linked =
                    self.hashed_names[file] || self.export_names(&origin).any(|name| !self.is_public(file, name));
                let name = if linked {
                    self.linked_name(&origin)
                } else {
                    self.origin_name(&origin)
                };
                if let Some((name, source)) = name {
                    wanted.push((name, source, origin));
                }
            }
        }
        wanted.sort_unstable_by(|a, b| (&a.0, a.2.file, &a.2.local).cmp(&(&b.0, b.2.file, &b.2.local)));
        for (base, source, origin) in wanted {
            let seen: Vec<usize> = std::iter::once(origin.file)
                .chain(importers.get(&origin).into_iter().flatten().copied())
                .collect();
            let mut name = base.clone();
            let mut n = 0;
            while seen.iter().any(|&file| taken[file].contains(&name)) {
                n += 1;
                name = format!("{base}${n}");
            }
            for &file in &seen {
                taken[file].insert(name.clone());
            }
            names[origin.file].insert(origin.local, (name, source));
        }
        names
    }
}

/// `default_export` / `default_3`: the fallback names of a default export,
/// which say nothing across files (`<chunk>_default` does).
fn is_generic_default_name(name: &str) -> bool {
    name == "default_export"
        || name
            .strip_prefix("default_")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A short identifier per file: the file name without its content hash or a
/// `chunk-` prefix, camel-cased; the full name where two files would share one.
fn file_idents(files: &[IndexedFile]) -> Vec<String> {
    let short: Vec<String> = files.iter().map(|f| file_ident(&f.path, true)).collect();
    let mut counts: FxHashMap<&str, usize> = FxHashMap::default();
    for ident in &short {
        *counts.entry(ident.as_str()).or_default() += 1;
    }
    files
        .iter()
        .zip(&short)
        .map(|(f, ident)| {
            if counts[ident.as_str()] == 1 {
                ident.clone()
            } else {
                file_ident(&f.path, false)
            }
        })
        .collect()
}

pub(super) fn file_ident(path: &str, strip: bool) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let mut stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    if strip {
        // `[name]-[hash]` with an 8-character hash (vite, rollup, esbuild).
        let cut = stem.len().wrapping_sub(9);
        if stem.len() > 9 && stem.is_char_boundary(cut) && stem.as_bytes()[cut] == b'-' {
            stem = &stem[..cut];
        }
        if let Some(rest) = stem.strip_prefix("chunk-").or_else(|| stem.strip_prefix("chunk.")) {
            stem = rest;
        }
    }
    let mut ident = String::new();
    let mut upper = false;
    for c in stem.chars() {
        if c.is_ascii_alphanumeric() || c == '$' {
            if upper && !ident.is_empty() {
                ident.extend(c.to_uppercase());
            } else {
                ident.push(c);
            }
            upper = false;
        } else {
            upper = true;
        }
    }
    if ident.is_empty() || ident.starts_with(|c: char| c.is_ascii_digit()) {
        ident.insert_str(0, "chunk");
    }
    ident
}
