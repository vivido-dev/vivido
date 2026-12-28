//! Keep published parser dependencies compatible with Vivido's terminal handler.

// Rust guideline compliant 2026-10-07

use semver::{Version, VersionReq};

#[test]
fn published_parser_dependency_rejects_releases_without_current_handler_api() {
    let manifest: toml::Value = toml::from_str(include_str!("../Cargo.toml")).unwrap();
    let requirement = manifest["dependencies"]["vvte"]["version"].as_str().unwrap();
    let requirement = VersionReq::parse(requirement).unwrap();

    // Packaging removes the local path, so older registry releases must be rejected.
    for patch in 0..=3 {
        let version = Version::new(0, 15, patch);
        assert!(
            !requirement.matches(&version),
            "vvte {version} lacks the private modes and attributes the handler matches"
        );
    }
    assert!(requirement.matches(&Version::new(0, 16, 0)));
}
