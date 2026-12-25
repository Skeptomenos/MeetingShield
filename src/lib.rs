//! Meeting Shield, Rune rewrite.
//!
//! Module ownership (see `_planning/plans/rune-interface-workers.md`):
//!
//! - Integration owns `state`, `ui`, `demo`, `engine_adapter`, `shell`, `main` and the lockfile.
//! - The agenda worker owns `agenda` and `alerts`.
//! - The settings worker owns `settings` and `settings/`.
//! - The native worker owns `native` and `native/`.
//!
//! The published contracts are [`state::State`], [`state::Action`], [`ui::theme`], the control
//! kit in [`ui`], and [`ui::app_view`].

#![forbid(unsafe_code)]

pub mod agenda;
pub mod alerts;
pub mod demo;
pub mod diagnostics;
pub mod engine_adapter;
pub mod google;
pub mod migration;
pub mod native;
#[cfg(test)]
mod parity_tests;
pub mod production;
pub mod settings;
pub mod shell;
pub mod state;
pub mod storage;
#[cfg(test)]
pub mod testkit;
pub mod ui;
