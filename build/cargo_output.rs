//! Locate the Cargo profile directory for Windows runtime staging.

// Rust guideline compliant 2026-10-07

use std::path::Path;

pub(super) fn profile_directory(out_dir: &Path) -> Option<&Path> {
    // Cargo can place the package name and hash in one directory or two.
    out_dir.ancestors().find(|path| path.ends_with("build")).and_then(Path::parent)
}
