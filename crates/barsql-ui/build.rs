use std::env;
use std::process::Command;

// The unoptimized macOS test binary outgrows the 16 MB of __eh_frame ld can index, which only slows unwinding
// (rust-lang/rust#159105). The flag that silences ld's warning came with Xcode 27, and older linkers fail on it.
fn main() {
    const FLAG: &str = "-no_warn_eh_frame_too_large";
    println!("cargo:rerun-if-changed=build.rs");
    let unoptimized_macos =
        env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") && env::var("OPT_LEVEL").as_deref() == Ok("0");
    if unoptimized_macos && Command::new("ld").args([FLAG, "-v"]).output().is_ok_and(|out| out.status.success()) {
        println!("cargo:rustc-link-arg=-Wl,{FLAG}");
    }
}
