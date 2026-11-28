use oxc_syntax::symbol::SymbolId;
use rustc_hash::FxHashSet;

pub(super) const FACTORY_PARAMS: [&str; 3] = ["__turbopack_context__", "module", "exports"];
pub(super) const ASYNC_BODY_PARAMS: [&str; 2] =
    ["__turbopack_handle_async_dependencies__", "__turbopack_async_result__"];

/// Runtime function names by context member, from
/// `turbopack-ecmascript-runtime` (`contextPrototype.<member> = <name>`).
pub(super) const RUNTIME_MEMBERS: [(&str, &str); 19] = [
    ("A", "asyncLoader"),
    ("C", "clearChunkCache"),
    ("M", "moduleFactories"),
    ("P", "resolveAbsolutePath"),
    ("R", "resolvePathFromModule"),
    ("S", "esmReexport"),
    ("U", "relativeURL"),
    ("f", "moduleContext"),
    ("i", "esmImport"),
    ("j", "dynamicExport"),
    ("n", "exportNamespace"),
    ("q", "exportUrl"),
    ("r", "commonJsRequire"),
    ("s", "esmExport"),
    ("t", "runtimeRequire"),
    ("v", "exportValue"),
    ("x", "externalRequire"),
    ("y", "externalImport"),
    ("z", "requireStub"),
];

/// Members whose function depends on the runtime, named once it is known.
pub(super) const RUNTIME_SPECIFIC_MEMBERS: [&str; 4] = ["F", "L", "c", "l"];

pub(super) const NODE_RUNTIME_CONSTANTS: [&str; 3] = ["RUNTIME_PUBLIC_PATH", "RELATIVE_ROOT_PATH", "ASSET_PREFIX"];

/// Members only the Node.js runtime installs (externals).
pub(super) const NODE_RUNTIME_MEMBERS: [&str; 2] = ["x", "y"];

pub(super) const VERSIONED_MEMBERS: [&str; 6] = ["X", "a", "b", "h", "u", "w"];

/// Members whose meaning changed between runtime versions, named by what is
/// installed: a function (and what it constructs) or a value. Next.js 16.0
/// installs `b = getWorkerBlobURL`, 16.2 `b = createWorker`, 16.4
/// `b = RUNTIME_CHUNK_BASE_PATH`; `w` was `loadWebAssembly` before it became
/// the Node.js `RUNTIME_ROOT`.
pub(super) fn versioned_member_name(member: &str, function: Option<&FunctionFacts>) -> Option<&'static str> {
    Some(match (member, function) {
        ("X", None) => "ASSET_SUFFIX",
        ("a", Some(_)) => "asyncModule",
        ("b", None) => "RUNTIME_CHUNK_BASE_PATH",
        ("b", Some(f)) if f.constructs.contains("Blob") => "getWorkerBlobURL",
        ("b", Some(f)) if f.constructs.contains("Worker") || f.constructs.contains("SharedWorker") => "createWorker",
        ("h", Some(_)) => "getChunkRelativeUrl",
        ("u", Some(_)) => "loadWebAssemblyModule",
        ("w", None) => "RUNTIME_ROOT",
        ("w", Some(_)) => "loadWebAssembly",
        _ => return None,
    })
}

/// How a runtime function passes an argument, for [`RUNTIME_CALLS`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Arg {
    /// The caller's parameter at this index.
    Param(usize),
    /// `this.m`, the calling module.
    ThisModule,
    /// `this.m.id`.
    ThisModuleId,
    Any,
}

/// `(caller, arguments, callee)`: calls between runtime functions that are
/// the same in Next.js 16.0 to 16.5 (`shared/runtime/runtime-utils.ts`,
/// `browser/runtime/base/runtime-base.ts`, `nodejs/runtime/*.ts`). A named
/// caller names the function it calls this way, unless the minifier inlined
/// it (then the arguments differ).
pub(super) const RUNTIME_CALLS: [(&str, &[Arg], &str); 9] = [
    (
        "esmImport",
        &[Arg::Param(0), Arg::ThisModule],
        "getOrInstantiateModuleFromParent",
    ),
    (
        "commonJsRequire",
        &[Arg::Param(0), Arg::ThisModule],
        "getOrInstantiateModuleFromParent",
    ),
    (
        "getOrInstantiateModuleFromParent",
        &[Arg::Param(0), Arg::Any, Arg::Any],
        "instantiateModule",
    ),
    (
        "getOrInstantiateRuntimeModule",
        &[Arg::Param(0), Arg::Param(1)],
        "instantiateRuntimeModule",
    ),
    (
        "instantiateRuntimeModule",
        &[Arg::Param(1), Arg::Any, Arg::Param(0)],
        "instantiateModule",
    ),
    (
        "loadChunk",
        &[Arg::Any, Arg::ThisModuleId, Arg::Param(0)],
        "loadChunkInternal",
    ),
    (
        "loadChunkByUrl",
        &[Arg::Any, Arg::ThisModuleId, Arg::Param(0)],
        "loadChunkByUrlInternal",
    ),
    // Next.js 16.4 splits merged chunks first; before, `loadChunkByUrlInternal`
    // loaded the whole chunk itself.
    (
        "loadChunkByUrlInternal",
        &[Arg::Param(0), Arg::Param(1), Arg::Any],
        "loadChunkByUrlWhole",
    ),
    ("loadRuntimeChunk", &[Arg::Param(0), Arg::Any], "loadRuntimeChunkPath"),
];

/// Anchored functions that build their message: they return it. Next.js 16.0
/// also throws the message inline in `instantiateModule`.
pub(super) const MESSAGE_BUILDERS: [&str; 1] = ["factoryNotAvailableMessage"];

/// What [`NameCollector`] saw inside a minified runtime function declaration.
#[derive(Default)]
pub(super) struct FunctionFacts {
    pub(super) params: Vec<SymbolId>,
    /// Calls of other functions, with the shape of their arguments.
    pub(super) calls: Vec<(SymbolId, Vec<Arg>)>,
    /// Global constructors it calls with `new`.
    pub(super) constructs: FxHashSet<&'static str>,
}

/// The runtime-specific name of the function installed as `member`, from
/// `browser/runtime/base/*.ts`, `nodejs/runtime/*.ts` and their `dev-base.ts`.
/// A development Node.js runtime installs `l` twice; the later
/// (`override_`) one loads chunks on demand.
pub(super) fn runtime_member_name(member: &str, node: bool, dev: bool, override_: bool) -> Option<&'static str> {
    Some(match (member, node) {
        ("F", false) => "placeholderFileUrl",
        ("F", true) => "resolveFileUrl",
        ("L", false) => "loadChunkByUrl",
        ("L", true) => "loadChunkAsyncByUrl",
        ("c", _) if dev => "devModuleCache",
        ("c", _) => "moduleCache",
        ("l", false) => "loadChunk",
        ("l", true) if dev && override_ => "loadChunkAsyncOnDemand",
        ("l", true) => "loadChunkAsync",
        _ => return None,
    })
}

/// Runtime functions by a string the runtime source writes only inside them
/// (template literals as their quasis joined by `${}`), from
/// `turbopack-ecmascript-runtime/js/src/**` (Next.js 16.4 output). They name
/// the minified functions of a production runtime and of the development
/// runtime's HMR code. A message names a function only after the runtime's
/// structure (members, [`RUNTIME_CALLS`]) had its say: a message moved into
/// another function in another version (16.0/16.2 wrote "Failed to load
/// chunk" in what is `loadChunkByUrlInternal` there) then loses.
pub(super) const RUNTIME_FUNCTION_ANCHORS: [(&str, &str); 19] = [
    ("Unknown chunk update type: ${}", "applyChunkListUpdate"),
    ("Unknown merged chunk update type", "computeChangedModules"),
    (
        "cannot apply update: unaccepted module. ${}.",
        "computedInvalidatedModules",
    ),
    ("invalid mode: ${}", "disposeModule"),
    ("can't infer type of chunk from URL ${}", "doLoadChunk"),
    (
        "[Server HMR] No update handler registered to receive message",
        "emitMessage",
    ),
    ("unexpected tag: ${}", "esm"),
    (
        "Module ${} was instantiated ${}, but the module factory is not available.",
        "factoryNotAvailableMessage",
    ),
    ("Dependency chain: ${}", "formatDependencyChain"),
    ("chunk path empty but not in a worker", "getChunkFromRegistration"),
    ("[Server HMR] Update failed, full reload needed:", "handleNodejsUpdate"),
    (
        "[Server HMR] Server HMR client is already initialized",
        "initializeServerHmr",
    ),
    (
        "malformed chunk format, expected a factory function",
        "installCompressedModuleFactories",
    ),
    ("Invariant: ${}", "invariant"),
    ("Failed to load chunk ${} from module ${}", "loadChunkAsync"),
    ("Failed to load chunk ${} ${}${}", "loadChunkByUrlWhole"),
    (" from runtime for chunk ${}", "loadRuntimeChunkPath"),
    ("Refusing to load script from foreign origin: ", "sameOriginUrl"),
    (
        "As an immediate workaround, try hard-reloading the page, clearing the browser cache, or unregistering any service workers.",
        "instantiateModuleShared",
    ),
];
