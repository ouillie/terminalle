use std::env::{var, var_os};
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let ghostty_dir = PathBuf::from(var_os("CARGO_MANIFEST_DIR").unwrap()).join("ghostty");
    let install_prefix = PathBuf::from(var_os("OUT_DIR").unwrap()).join("ghostty");

    println!("cargo:rerun-if-changed={}", ghostty_dir.display());

    let mut command = Command::new("zig");
    command
        .current_dir(&ghostty_dir)
        .arg("build")
        .arg("-Demit-lib-vt=true")
        .arg("--prefix")
        .arg(&install_prefix);
    if var("PROFILE").is_ok_and(|profile| profile == "release") {
        command.arg("-Doptimize=ReleaseFast");
    }
    let status = command
        .status()
        .expect("Failed to run build for libghostty");
    assert!(status.success(), "Failed building libghostty");

    let include_dir = install_prefix.join("include");
    assert_exists(&include_dir.join("ghostty/vt.h"));
    let lib_dir = install_prefix.join("lib");
    let static_library = lib_dir.join("libghostty-vt.a");
    assert_exists(&static_library);
    println!(
        "cargo:rustc-link-arg-bin=terminalle={}",
        static_library.display()
    );
    println!("cargo:include={}", include_dir.display());

    generate_bindings(&include_dir);
}

fn assert_exists(path: &Path) {
    assert!(
        path.exists(),
        "expected ghostty build output at {}",
        path.display(),
    );
}

fn generate_bindings(include_dir: &Path) {
    let bindings = bindgen::Builder::default()
        .header(include_dir.join("ghostty/vt.h").display().to_string())
        .clang_arg(format!("-I{}", include_dir.display()))
        .clang_arg("-DGHOSTTY_STATIC")
        .allowlist_function("ghostty_.*")
        .allowlist_type("Ghostty.*")
        .allowlist_var("GHOSTTY_.*")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("failed to generate libghostty-vt bindings");

    bindings
        .write_to_file(PathBuf::from(var_os("OUT_DIR").unwrap()).join("ghostty_vt.rs"))
        .expect("failed to write libghostty-vt bindings");
}
