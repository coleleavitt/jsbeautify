//! Turbopack chunk splitting for `extract-modules`, `split-chunks` and the
//! `split-sources` fallback.
//!
//! [`detect_turbopack_chunk`] reads every `TURBOPACK.push([…])` registration and
//! Node.js `module.exports = […]` chunk (see
//! [`crate::ast_deobfuscate::turbopack::shapes`]) and records, per module
//! factory, its module ids, its source range, the exports it declares through
//! `__turbopack_context__.s([…])`, the modules scope-hoisted into it
//! (`__turbopack_context__.s([…], id)`), the module ids it loads with
//! `.i(id)`, `.r(id)` or `.A(id)` and the externals it requires with `.x(…)` /
//! `.y(…)`, its `.S([…])` re-exports, the `require.context` map it exports,
//! the Next.js edge entry it registers in `self._ENTRIES`, and the
//! `// MERGED MODULE: <ident>` markers unminified scope-hoisted factories
//! carry. It also records the chunk paths of development chunk lists and
//! Node.js entries. [`TurbopackChunk::write_modules`] writes each factory as a
//! one-module chunk that registers exactly like the original.
//!
//! This module only reads and splits chunks; renaming inside a chunk is the
//! [`crate::ast_deobfuscate::turbopack`] pass, which shares the registration
//! and context-call shape matchers in its `shapes` module.

use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::Serialize;

pub use merged::MergedModule;

mod factory_scan;
mod finder;
mod merged;
mod output;

use finder::RegistrationFinder;

use crate::ast_deobfuscate::semantic;
pub use crate::ast_deobfuscate::turbopack::shapes::LoaderChunk;

/// The Turbopack registrations of one chunk file.
#[derive(Debug, Clone, Serialize)]
pub struct TurbopackChunk {
    pub registrations: Vec<ChunkRegistration>,
    /// The `//# debugId=<uuid>` of a chunk built with debug ids
    /// (`turbopack-core/src/code_builder.rs`). Its prelude
    /// `;!function(){…e._debugIds[stack] = "<uuid>"…}();` registers the id for
    /// error reporters at load time, so it stays in every output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debug_id: Option<String>,
}

/// How a chunk hands its contents to the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChunkFormat {
    /// `TURBOPACK.push([script, …])`.
    Browser,
    /// `module.exports = […]`, `require`d by the Node.js runtime.
    Node,
    /// `TURBOPACK_CHUNK_LISTS.push({ script, chunks, source })` (development).
    ChunkList,
    /// `var R = require("…[turbopack]_runtime.js")(path); R.c(chunk); R.m(id)`.
    NodeEntry,
}

/// One `TURBOPACK.push([script, …])` call, Node.js chunk, chunk list or
/// Node.js entry.
#[derive(Debug, Clone, Serialize)]
pub struct ChunkRegistration {
    pub format: ChunkFormat,
    /// Source text of the registration's callee, e.g.
    /// `(globalThis.TURBOPACK||(globalThis.TURBOPACK=[])).push`,
    /// `module.exports`, or the entry's `require("./[turbopack]_runtime.js")`.
    pub callee: String,
    /// Source text of the chunk path or `document.currentScript` element (the
    /// entry's own path for a Node.js entry); `None` for a Node.js chunk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// `otherChunks` of the runtime chunk's registration, the `chunks` of a
    /// chunk list, or the chunks a Node.js entry loads with `R.c(…)`.
    pub other_chunks: Vec<String>,
    /// `runtimeModuleIds` of the runtime chunk's registration, or the modules a
    /// Node.js entry evaluates with `R.m(…)`.
    pub runtime_module_ids: Vec<String>,
    pub modules: Vec<ModuleFactory>,
}

/// One module factory and the module ids it is registered under.
#[derive(Debug, Clone, Serialize)]
pub struct ModuleFactory {
    /// The chunk item's id first, then the ids of scope-hoisted modules other
    /// chunks may import through this factory.
    pub ids: Vec<String>,
    /// [`Self::ids`] as written in the chunk: a string id such as
    /// `"123456789012345678"` (above `Number.MAX_SAFE_INTEGER`) stays a string.
    #[serde(skip)]
    pub id_literals: Vec<String>,
    /// Byte range of the factory function in the chunk source.
    pub start: usize,
    pub end: usize,
    /// The factory runs in strict mode without its own directive saying so.
    pub strict: bool,
    pub exports: Vec<String>,
    pub hoisted: Vec<HoistedModule>,
    pub dependencies: Vec<String>,
    /// Requests loaded with `__turbopack_context__.x(…)` / `.y(…)`.
    pub externals: Vec<String>,
    /// `__turbopack_context__.S([…])` groups.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reexports: Vec<Reexport>,
    /// The `require.context` map the module exports: `(key, module id)`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_map: Vec<(String, String)>,
    /// The Next.js edge entry (`self._ENTRIES["middleware_<page>"]`) it registers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_entry: Option<String>,
    /// What an async loader module (`ctx.A(id)` calls it) loads and imports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub async_loader: Option<AsyncLoaderModule>,
    /// The path a static asset module exports (`ctx.q(path)`, `ctx.v(path)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    /// `// MERGED MODULE: <ident>` markers of an unminified scope-hoisted factory.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<MergedModule>,
}

/// An async loader module: `ctx.A(loader)` loads `chunks`, then imports `module`
/// (`turbopack-ecmascript/src/async_chunk/module.rs`).
#[derive(Debug, Clone, Serialize)]
pub struct AsyncLoaderModule {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    pub chunks: Vec<LoaderChunk>,
}

/// One `esmReexport` group: exports forwarded from `from` (a module id, or
/// `None` for an already imported namespace) as `(exported, imported)` pairs.
#[derive(Debug, Clone, Serialize)]
pub struct Reexport {
    pub from: Option<String>,
    pub names: Vec<(String, String)>,
}

/// A module merged into another module's factory by scope hoisting; its
/// exports are declared with `__turbopack_context__.s([…], id)`.
#[derive(Debug, Clone, Serialize)]
pub struct HoistedModule {
    pub id: String,
    pub exports: Vec<String>,
}

impl ModuleFactory {
    #[must_use]
    pub fn id(&self) -> &str {
        &self.ids[0]
    }

    #[must_use]
    pub const fn range(&self) -> Range<usize> {
        self.start..self.end
    }
}

/// The Turbopack registrations in `source`, or `None` when it has none.
#[must_use]
pub fn detect_turbopack_chunk(source: &str) -> Option<TurbopackChunk> {
    crate::stack::run_on_sized_stack(source.len(), || detect_on_current_stack(source))
}

fn detect_on_current_stack(source: &str) -> Option<TurbopackChunk> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::cjs()).parse();
    if parsed.fatal_error {
        return None;
    }
    let program = parsed.program;
    let scoping = semantic::scoping(&program);
    let markers: Vec<(usize, String)> = program
        .comments
        .iter()
        .filter_map(|comment| {
            let content = comment.content_span();
            source[content.start as usize..content.end as usize]
                .strip_prefix(" MERGED MODULE: ")
                .map(|ident| (comment.span.start as usize, ident.trim_end().to_string()))
        })
        .collect();
    let mut finder = RegistrationFinder {
        source,
        scoping: &scoping,
        markers: &markers,
        registrations: Vec::new(),
        entry: None,
    };
    finder.visit_program(&program);
    (!finder.registrations.is_empty()).then(|| TurbopackChunk {
        registrations: finder.registrations,
        debug_id: debug_id(source, &program.comments),
    })
}

/// The id of a `//# debugId=<uuid>` comment.
#[must_use]
pub fn debug_id(source: &str, comments: &[oxc_ast::Comment]) -> Option<String> {
    comments.iter().rev().find_map(|comment| {
        let content = comment.content_span();
        source[content.start as usize..content.end as usize]
            .strip_prefix("# debugId=")
            .map(|id| id.trim().to_string())
    })
}

fn text(source: &str, span: oxc_span::Span) -> String {
    source[span.start as usize..span.end as usize].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHUNK: &str = r#";!function(){var e=1}();
(globalThis.TURBOPACK||(globalThis.TURBOPACK=[])).push(["object"==typeof document?document.currentScript:void 0,
(()=>{"use strict";return[7,e=>{e.v(1)}]})(),
983,e=>{"use strict";var t=e.i(913777),r=e.A(5);function n(){}e.s(["Spinner",0,n,"value",()=>t,v=>{t=v}]);e.s(["inner",()=>n],784018);function f(e){e.r(1)}},
11,"[project]/a.js",(e,t,r)=>{t.exports=e.r(913777)}
]);
//# sourceMappingURL=c.js.map"#;

    fn chunk() -> TurbopackChunk {
        detect_turbopack_chunk(CHUNK).expect("turbopack chunk")
    }

    #[test]
    fn reads_factories_ids_exports_and_hoisted_modules() {
        let chunk = chunk();
        assert_eq!(chunk.registrations.len(), 1);
        let modules: Vec<_> = chunk.modules().collect();
        assert_eq!(modules.len(), 3);
        assert_eq!(modules[0].ids, ["7"]);
        assert!(modules[0].strict, "strict IIFE factory");
        assert_eq!(modules[1].ids, ["983"]);
        assert!(!modules[1].strict, "has its own directive");
        assert_eq!(modules[1].exports, ["Spinner", "value"]);
        assert_eq!(modules[1].hoisted.len(), 1);
        assert_eq!(modules[1].hoisted[0].id, "784018");
        assert_eq!(modules[1].hoisted[0].exports, ["inner"]);
        assert_eq!(
            modules[1].dependencies,
            ["913777", "5"],
            "shadowed `e.r(1)` is not a dependency"
        );
        assert_eq!(modules[2].ids, ["11", "[project]/a.js"]);
        assert!(CHUNK[modules[2].range()].starts_with("(e,t,r)=>"));
    }

    #[test]
    fn module_files_reregister_one_factory_each() {
        let files = chunk().module_files(CHUNK);
        let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "module_7.js",
                "module_983.js",
                "module_11.js",
                "hoisted/module_784018.js"
            ]
        );
        let (_, strict) = &files[0];
        assert!(strict.contains("\"use strict\";\n(globalThis.TURBOPACK||(globalThis.TURBOPACK=[])).push([\"object\"==typeof document?document.currentScript:void 0, 7, e=>{e.v(1)}]);"), "{strict}");
        let (_, aliased) = &files[2];
        assert!(
            aliased.starts_with("// Turbopack module 11 (also registered as [project]/a.js)\n"),
            "{aliased}"
        );
        assert!(aliased.contains(", 11, \"[project]/a.js\", (e,t,r)=>"), "{aliased}");
        let (_, stub) = &files[3];
        assert!(stub.contains("scope-hoisted into module 983 (module_983.js)"), "{stub}");
        for (name, contents) in &files {
            let allocator = Allocator::default();
            let parsed = Parser::new(&allocator, contents, SourceType::cjs()).parse();
            assert!(parsed.diagnostics.is_empty(), "{name} must parse: {contents}");
            assert!(
                name.starts_with("hoisted/") || detect_turbopack_chunk(contents).is_some(),
                "{name}"
            );
        }
    }

    #[test]
    fn reads_runtime_registration() {
        let source = r#"(globalThis.TURBOPACK||(globalThis.TURBOPACK=[])).push([document.currentScript,{otherChunks:["static/chunks/a.js"],runtimeModuleIds:[570711]}]);"#;
        let chunk = detect_turbopack_chunk(source).expect("runtime registration");
        assert_eq!(chunk.module_count(), 0);
        assert_eq!(chunk.registrations[0].other_chunks, ["static/chunks/a.js"]);
        assert_eq!(chunk.registrations[0].runtime_module_ids, ["570711"]);
    }

    #[test]
    fn node_chunk_modules_reexport_one_factory_each() {
        let source = r#"(()=>{"use strict";module.exports=["[project]/src/a.ts [app-ssr] (ecmascript)",t=>{t.s(["f",0,1]),t.x("react",()=>require("react"))},12,13,(t,e,o)=>{e.exports=t.r(12)}]})();"#;
        let chunk = detect_turbopack_chunk(source).expect("node chunk");
        assert_eq!(chunk.registrations[0].format, ChunkFormat::Node);
        assert!(chunk.registrations[0].script.is_none());
        let modules: Vec<_> = chunk.modules().collect();
        assert_eq!(modules[0].ids, ["[project]/src/a.ts [app-ssr] (ecmascript)"]);
        assert!(modules[0].strict, "all-strict wrapper");
        assert_eq!(modules[0].externals, ["react"]);
        assert_eq!(modules[1].dependencies, ["12"]);
        let files = chunk.module_files(source);
        assert_eq!(files[0].0, "module_src_a_ts.js");
        assert!(
            files[0]
                .1
                .starts_with("// Turbopack module [project]/src/a.ts [app-ssr] (ecmascript)\n"),
            "{}",
            files[0].1
        );
        assert!(files[0].1.contains("// externals: react\n"), "{}", files[0].1);
        assert!(
            files[1]
                .1
                .ends_with("module.exports = [12, 13, (t,e,o)=>{e.exports=t.r(12)}];\n"),
            "{}",
            files[1].1
        );
        for (name, contents) in &files {
            let module = detect_turbopack_chunk(contents).unwrap_or_else(|| panic!("{name}: {contents}"));
            assert_eq!(module.registrations[0].format, ChunkFormat::Node);
        }
    }

    #[test]
    fn reads_chunk_lists_entries_and_bootstrap_objects() {
        let list = r#"(globalThis["TURBOPACK_CHUNK_LISTS"] || (globalThis["TURBOPACK_CHUNK_LISTS"] = [])).push({script: document.currentScript, chunks: ["static/chunks/a.js", "static/chunks/b.js"], source: "entry"});"#;
        let chunk = detect_turbopack_chunk(list).expect("chunk list");
        assert_eq!(chunk.registrations[0].format, ChunkFormat::ChunkList);
        assert_eq!(
            chunk.registrations[0].other_chunks,
            ["static/chunks/a.js", "static/chunks/b.js"]
        );

        let entry = "var R=require(\"../chunks/ssr/[turbopack]_runtime.js\")(\"server/app/page.js\")\nR.c(\"server/chunks/ssr/a.js\")\nR.c(\"server/chunks/ssr/b.js\")\nR.m(12)\nmodule.exports=R.m(34).exports";
        let chunk = detect_turbopack_chunk(entry).expect("node entry");
        let registration = &chunk.registrations[0];
        assert_eq!(registration.format, ChunkFormat::NodeEntry);
        assert_eq!(registration.callee, "require(\"../chunks/ssr/[turbopack]_runtime.js\")");
        assert_eq!(registration.script.as_deref(), Some("\"server/app/page.js\""));
        assert_eq!(
            registration.other_chunks,
            ["server/chunks/ssr/a.js", "server/chunks/ssr/b.js"]
        );
        assert_eq!(registration.runtime_module_ids, ["12", "34"]);

        let bootstrap = r#"(globalThis["TURBOPACK"] || (globalThis["TURBOPACK"] = [])).push({"otherChunks":["a.js",{"path":"b.js","included":[1],"excluded":[],"moduleChunks":[]}],"runtimeModuleIds":[7]});"#;
        let chunk = detect_turbopack_chunk(bootstrap).expect("bootstrap");
        assert!(chunk.registrations[0].script.is_none());
        assert_eq!(chunk.registrations[0].other_chunks, ["a.js", "b.js"]);
        assert_eq!(chunk.registrations[0].runtime_module_ids, ["7"]);
    }

    #[test]
    fn reads_reexports_context_maps_edge_entries_and_nested_lists() {
        let source = r#"(globalThis.TURBOPACK||(globalThis.TURBOPACK=[])).push(["chunks/a.js",[52482,e=>{e.S([96154,0,13477,"workAsyncStorage,f"])},16448,e=>{var n=e.i(26088);e.S([n,"getCacheSignal","a"],16449)}],52812,function(e){e.v({"./moon.js":{id:()=>3456,module:()=>e.r(3456)},"./star.js":{id:()=>28417,module:()=>e.r(28417)}})},28517,(e,t,n)=>{self._ENTRIES||={};let s=Promise.resolve().then(()=>e.i(55658));self._ENTRIES["middleware_app/page"]=new Proxy(s,{get(e,t){return e}})}]);"#;
        let chunk = detect_turbopack_chunk(source).expect("chunk with a nested list");
        let modules: Vec<_> = chunk.modules().collect();
        assert_eq!(modules.len(), 4);
        assert_eq!(modules[0].ids, ["52482"]);
        assert_eq!(modules[0].exports, ["workAsyncStorage"]);
        assert_eq!(modules[0].dependencies, ["96154", "13477"]);
        assert_eq!(modules[0].reexports.len(), 2);
        assert_eq!(modules[0].reexports[0].names.len(), 0);
        assert_eq!(
            modules[0].reexports[1].names,
            [("workAsyncStorage".to_string(), "f".to_string())]
        );
        assert_eq!(modules[1].exports.len(), 0);
        assert_eq!(modules[1].hoisted[0].id, "16449");
        assert_eq!(modules[1].hoisted[0].exports, ["getCacheSignal"]);
        assert_eq!(modules[1].reexports[0].from, None);
        assert_eq!(
            modules[2].context_map,
            [
                ("./moon.js".to_string(), "3456".to_string()),
                ("./star.js".to_string(), "28417".to_string())
            ]
        );
        assert_eq!(modules[2].dependencies, ["3456", "28417"]);
        assert_eq!(modules[3].edge_entry.as_deref(), Some("middleware_app/page"));
        let files = chunk.module_files(source);
        let reexporter = &files[0].1;
        assert!(
            reexporter.contains("// imports: 96154, 13477\n// re-exports from 13477: f as workAsyncStorage\n"),
            "{reexporter}"
        );
        assert!(
            files[2]
                .1
                .contains("// require.context: ./moon.js -> 3456, ./star.js -> 28417\n"),
            "{}",
            files[2].1
        );
        assert!(
            files[3]
                .1
                .contains("// edge entry: self._ENTRIES[\"middleware_app/page\"]\n"),
            "{}",
            files[3].1
        );
    }

    #[test]
    fn splits_merged_module_markers() {
        let source = "module.exports = [\n99665, ((__turbopack_context__) => {\n\"use strict\";\n\n// MERGED MODULE: [project]/src/app/api/hello/route.ts [app-route] (ecmascript)\n;\n// MERGED MODULE: [project]/src/lib/shared.ts [app-route] (ecmascript)\n;\nfunction greeting(name) {\n    return name;\n}\nconst VERSION = 1;\n;\nasync function GET() {}\n__turbopack_context__.s([\n    \"GET\",\n    0,\n    GET\n], 99665);\n}),\n];\n";
        let chunk = detect_turbopack_chunk(source).expect("node chunk");
        let module = chunk.modules().next().expect("one factory");
        let idents: Vec<_> = module.merged.iter().map(|m| m.ident.as_str()).collect();
        assert_eq!(
            idents,
            [
                "[project]/src/app/api/hello/route.ts [app-route] (ecmascript)",
                "[project]/src/lib/shared.ts [app-route] (ecmascript)"
            ]
        );
        let (route, shared) = (&module.merged[0], &module.merged[1]);
        assert_eq!(shared.parent, Some(0));
        assert!(source[route.start..route.end].ends_with("], 99665);"));
        assert!(
            source[shared.start..shared.end].ends_with("const VERSION = 1;"),
            "the route's removed import `;` starts its body"
        );
        let files = chunk.module_files(source);
        let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "module_99665.js",
                "hoisted/module_99665.js",
                "merged/module_src_app_api_hello_route_ts.js",
                "merged/module_src_lib_shared_ts.js"
            ]
        );
        assert!(
            files[0]
                .1
                .contains("// merged module: [project]/src/lib/shared.ts [app-route] (ecmascript)\n")
        );
        let shared = &files[3].1;
        assert!(
            shared.contains("is scope-hoisted into module 99665 (module_99665.js)"),
            "{shared}"
        );
        assert!(shared.contains("function greeting(name)"), "{shared}");
        assert!(!shared.contains("GET"), "{shared}");
        let route = &files[2].1;
        assert!(route.contains("async function GET() {}"), "{route}");
        assert!(
            route.contains("// (inlined here: [project]/src/lib/shared.ts"),
            "{route}"
        );
        assert!(!route.contains("function greeting"), "{route}");
    }

    /// Shapes from the unminified Next.js 16.4 build: an import variable after
    /// an inlined module returns to the importer's hoisted part, a statement
    /// reading an importer's import variable is the importer's, and `s(…, id)`
    /// ends a module.
    #[test]
    fn merged_module_extents_follow_hoisting() {
        let source = r#"module.exports = [
1, 2, ((__turbopack_context__) => {
"use strict";
// MERGED MODULE: [project]/a.js [ssr] (ecmascript)
;
var __TURBOPACK__imported__module__7__ = __turbopack_context__.i(7);
// MERGED MODULE: [project]/b.js [ssr] (ecmascript)
;
function b() {}
var __TURBOPACK__imported__module__8__ = __turbopack_context__.i(8);
// MERGED MODULE: [project]/c.js [ssr] (ecmascript)
;
var __TURBOPACK__imported__module__7__1 = __TURBOPACK__imported__module__7__;
;
const c = __TURBOPACK__imported__module__7__1.x;
__turbopack_context__.s(["c", 0, c], 2);
;
;
;
'use client';
const a = __TURBOPACK__imported__module__8__.y + b() + c;
__turbopack_context__.s(["a", 0, a], 1);
}),
];
"#;
        let chunk = detect_turbopack_chunk(source).expect("node chunk");
        let merged = &chunk.modules().next().expect("one factory").merged;
        let text = |m: &MergedModule| source[m.start..m.end].to_string();
        let own = |m: &MergedModule| -> Vec<&str> { m.own.iter().map(|&(s, e)| source[s..e].trim()).collect() };
        let (a, b, c) = (&merged[0], &merged[1], &merged[2]);
        assert_eq!((b.parent, c.parent), (Some(0), Some(0)));
        assert!(text(b).ends_with("function b() {}"), "{}", text(b));
        assert!(text(c).ends_with("], 2);"), "{}", text(c));
        assert!(text(a).ends_with("], 1);"), "{}", text(a));
        let a_own = own(a).join("\n");
        assert!(a_own.contains("__turbopack_context__.i(8)"), "{a_own}");
        assert!(a_own.contains("'use client';\nconst a ="), "{a_own}");
        assert!(!a_own.contains("function b"), "{a_own}");
    }

    #[test]
    fn reads_async_loaders_assets_debug_ids_and_string_ids() {
        let source = r#";!function(){try{var e=globalThis,n=(new e.Error).stack;n&&((e._debugIds||(e._debugIds={}))[n]="8b06e878-84da-932e-79ca-1f7f27f8946b")}catch(e){}}();
module.exports=[79095,a=>{a.v(b=>Promise.all(["server/chunks/ssr/heavy.js"].map(b=>a.l(b))).then(()=>b(34526)))},18400,function(e){e.q("server/chunks/add.wasm")},47678,a=>{a.v("/_next/static/media/w.ts"+(globalThis.NEXT_CLIENT_ASSET_SUFFIX||""))},"123456789012345678",e=>{e.A(79095)},5,e=>{e.v(t=>Promise.all([["static/chunks/m.js",["static/chunks/a.js","static/chunks/b.js"],[10,20]],{path:"static/chunks/c.js",included:[]}].map(t=>e.l(t))).then(()=>{}))}];
//# debugId=8b06e878-84da-932e-79ca-1f7f27f8946b"#;
        let chunk = detect_turbopack_chunk(source).expect("node chunk");
        assert_eq!(chunk.debug_id.as_deref(), Some("8b06e878-84da-932e-79ca-1f7f27f8946b"));
        let modules: Vec<_> = chunk.modules().collect();
        let loader = modules[0].async_loader.as_ref().expect("async loader");
        assert_eq!(loader.module.as_deref(), Some("34526"));
        assert_eq!(loader.chunks[0].path, "server/chunks/ssr/heavy.js");
        assert_eq!(modules[1].asset.as_deref(), Some("server/chunks/add.wasm"));
        assert_eq!(modules[2].asset.as_deref(), Some("/_next/static/media/w.ts"));
        let merged = &modules[4].async_loader.as_ref().expect("loader without module").chunks;
        assert_eq!(modules[4].async_loader.as_ref().unwrap().module, None);
        assert_eq!(merged[0].path, "static/chunks/m.js");
        assert_eq!(merged[0].components, ["static/chunks/a.js", "static/chunks/b.js"]);
        assert_eq!(merged[1].path, "static/chunks/c.js");
        let graph = chunk.dependency_graph();
        assert!(
            graph.contains(r#""123456789012345678" -> "34526" [style=dashed, label="import()"];"#),
            "{graph}"
        );
        let files = chunk.module_files(source);
        assert!(
            files[0]
                .1
                .contains("// async loader: loads [server/chunks/ssr/heavy.js], then imports 34526\n"),
            "{}",
            files[0].1
        );
        assert!(
            files[1].1.contains("// asset: server/chunks/add.wasm\n"),
            "{}",
            files[1].1
        );
        assert!(
            files[3]
                .1
                .contains(r#"module.exports = ["123456789012345678", e=>{e.A(79095)}];"#),
            "a string id above MAX_SAFE_INTEGER stays a string: {}",
            files[3].1
        );
    }

    #[test]
    fn ignores_other_bundles() {
        assert!(detect_turbopack_chunk("(self.webpackChunk=self.webpackChunk||[]).push([[1],{1(e){}}]);").is_none());
        assert!(detect_turbopack_chunk("var a = [1, function(){}]; a.push([2, e=>{}]);").is_none());
    }
}
