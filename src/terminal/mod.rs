//! Vivido - The GPU Enhanced Terminal.

#![warn(rust_2018_idioms)]
#![deny(clippy::all, clippy::if_not_else, clippy::enum_glob_use)]
#![cfg_attr(clippy, deny(warnings))]

/// Event types and operations.
pub mod event;
pub mod event_loop;
pub mod graphics;
pub mod grid;
pub mod index;
pub mod osc52;
pub mod selection;
mod shell_zones;
pub mod sync;
pub mod term;
/// Thread types and operations.
pub mod thread;
mod tmux;
pub mod tty;

#[cfg(all(test, vivido_ref_tests))]
mod ref_tests;

pub use crate::terminal::grid::Grid;
pub use crate::terminal::term::Term;
pub use vvte;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) mod ssh_input_helper;
