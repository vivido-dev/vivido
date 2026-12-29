#![cfg(windows)]

use std::fs;
use std::path::Path;

#[path = "../build/cargo_output.rs"]
mod cargo_output;

#[test]
fn runtime_staging_handles_both_cargo_package_layouts() {
    let profile = Path::new("build/target/x86_64-pc-windows-msvc/release");
    for suffix in ["build/vivido-0123456789abcdef/out", "build/vivido/0123456789abcdef/out"] {
        assert_eq!(cargo_output::profile_directory(&profile.join(suffix)), Some(profile));
    }
    assert_eq!(cargo_output::profile_directory(Path::new("target/debug/vivido/out")), None);
}

#[test]
fn cargo_build_stages_native_runtimes_beside_vivido() {
    let binary = Path::new(env!("CARGO_BIN_EXE_vivido"));
    let output_directory = binary.parent().expect("Vivido binary has no parent directory");
    let names: Vec<_> = fs::read_dir(output_directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();

    for family in ["avcodec-", "avutil-", "swscale-", "swresample-"] {
        assert!(
            names.iter().any(|name| name.starts_with(family) && name.ends_with(".dll")),
            "{family}*.dll was not staged beside {}",
            binary.display()
        );
    }
    assert!(
        names.iter().any(|name| name.eq_ignore_ascii_case("dav1d.dll")),
        "dav1d.dll was not staged beside {}",
        binary.display()
    );
    for runtime in ["dxcompiler.dll", "dxil.dll"] {
        assert!(
            names.iter().any(|name| name.eq_ignore_ascii_case(runtime)),
            "{runtime} was not staged beside {}",
            binary.display()
        );
    }
    for runtime in ["conpty.dll", "OpenConsole.exe"] {
        assert!(
            names.iter().any(|name| name.eq_ignore_ascii_case(runtime)),
            "{runtime} was not staged beside {}",
            binary.display()
        );
    }
}
