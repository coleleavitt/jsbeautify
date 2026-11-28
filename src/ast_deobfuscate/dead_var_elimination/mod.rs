//! Removal of bindings that are never read.
//!
//! Works from resolved symbols and references, not from control flow:
//! unreachable branches and statements after a jump are removed by
//! [`super::dead_code`] instead.

use oxc_traverse::TraverseCtx;

use crate::ast_deobfuscate::state::DeobfuscateState;

pub type Ctx<'a> = TraverseCtx<'a, DeobfuscateState>;

mod collector;
mod eliminator;
mod sweep;
mod types;

pub use collector::DeadVarCollector;
pub use eliminator::DeadVarEliminator;
pub use sweep::{DeadVarSweepResult, eliminate_dead_vars};

#[cfg(test)]
mod tests;
