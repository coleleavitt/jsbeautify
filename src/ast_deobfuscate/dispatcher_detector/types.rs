use rustc_hash::{FxHashMap, FxHashSet};

/// Maps dispatcher function name → info about its cases.
pub type DispatcherMap = FxHashMap<String, DispatcherInfo>;

/// Metadata about a single CFF dispatcher function.
#[derive(Debug)]
pub struct DispatcherInfo {
    pub name: String,
    pub alt_name: Option<String>,
    pub state_param: String,
    pub args_param: String,
    /// Labels of the identifier-tested case clauses.
    pub cases: FxHashSet<String>,
    pub has_default: bool,
}
