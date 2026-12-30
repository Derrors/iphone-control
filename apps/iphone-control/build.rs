//! Link settings of the `iphone-control` executable.

/// Main-thread stack on Windows, the same as the usual 8 MiB on Linux and macOS.
const WINDOWS_STACK_BYTES: u32 = 8 * 1024 * 1024;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Windows reserves 1 MiB for the main thread by default. Parsing the command line builds every subcommand on that
    // stack, which takes about that much in a debug build, so each command died of a stack overflow at start.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let arg = match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
            Ok("msvc") => format!("/STACK:{WINDOWS_STACK_BYTES}"),
            _ => format!("-Wl,--stack,{WINDOWS_STACK_BYTES}"),
        };
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
