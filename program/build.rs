//! Builds the frame pacer (code/pacer.m) for both Intel and Apple Silicon. The
//! game runs as an Intel program, but the pacer is built for both, like
//! Bridgeplay's overlay. The launcher includes it, and saves it next to itself.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let source = "code/pacer.m";
    println!("cargo::rerun-if-changed={source}");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let pacer = out.join("pacer.dylib");
    // Warnings show, but don't fail the build: a newer Xcode can add some.
    let status = Command::new("/usr/bin/xcrun")
        .args(["clang", "-O2", "-Wall", "-dynamiclib"])
        .args([
            "-arch",
            "x86_64",
            "-arch",
            "arm64",
            "-mmacosx-version-min=12.0",
        ])
        .args([
            "-framework",
            "CoreFoundation",
            "-framework",
            "CoreGraphics",
            "-framework",
            "QuartzCore",
            "-lobjc",
            "-o",
        ])
        .arg(&pacer)
        .arg(source)
        .status()
        .expect("the pacer needs Xcode or its Command Line Tools");
    assert!(status.success(), "building the frame pacer failed");
}
