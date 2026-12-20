use std::{
    collections::hash_map::DefaultHasher,
    env, fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};

use cmake::Config;

const WRAPPER_DIR: &str = "vst3-wrapper";
/// Checked into the wrapper's sources, which include it as `"bindings.h"`.
const BINDINGS: &str = "vst3-wrapper/source/bindings.h";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed={WRAPPER_DIR}/CMakeLists.txt");
    println!("cargo:rerun-if-changed={WRAPPER_DIR}/source");
    println!("cargo:rerun-if-env-changed=VSTSDK_DIR");

    let crate_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Only rewrites the header when its contents change, so the C++ isn't needlessly rebuilt.
    cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .generate()
        .expect("Unable to generate bindings")
        .write_to_file(BINDINGS);

    let mut dst = out_dir.join("build");
    let stamp_path = out_dir.join("vst3wrapper.stamp");
    let stamp = wrapper_stamp();
    if fs::read_to_string(&stamp_path).ok().as_deref() != Some(stamp.as_str()) {
        dst = Config::new(WRAPPER_DIR)
            .build_target("vst3wrapper")
            .profile("Release")
            .no_default_flags(true)
            // .cxxflag("-stdlib=libc++") // macos
            .build()
            .join("build");
        let _ = fs::write(&stamp_path, stamp);
    }

    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        dst.push("Release");
        println!("cargo:rustc-link-lib=ole32");
    } else if env::var("CARGO_CFG_TARGET_OS") == Ok("linux".to_string()) {
        println!("cargo:rustc-link-lib=stdc++fs");
    } else if env::var("CARGO_CFG_TARGET_OS") == Ok("macos".to_string()) {
        println!("cargo:rustc-link-lib=dylib=objc");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=c++");
    }

    println!("cargo:rustc-link-search=native={}", dst.display());
    println!("cargo:rustc-link-lib=static=vst3wrapper");
    println!("cargo:rustc-link-lib=static=VST_SDK");
}

/// Hash of the C++ inputs, so Rust-only edits (which rerun this script for cbindgen) skip CMake.
fn wrapper_stamp() -> String {
    let mut hasher = DefaultHasher::new();
    env::var_os("VSTSDK_DIR").hash(&mut hasher);
    hash_dir(Path::new(WRAPPER_DIR), &mut hasher);
    hasher.finish().to_string()
}

fn hash_dir(dir: &Path, hasher: &mut DefaultHasher) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            hash_dir(&path, hasher);
        } else if let Ok(contents) = fs::read(&path) {
            path.hash(hasher);
            contents.hash(hasher);
        }
    }
}
