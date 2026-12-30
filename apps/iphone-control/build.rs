//! Sets the Windows main-thread stack reserve to 8 MiB to match Linux/macOS defaults.
//!
//! Unoptimized debug builds of `clap`'s derived subcommands and large async state machines
//! otherwise risk exhausting Windows's 1 MiB default main-thread stack even before the
//! runtime starts. Setting only the reserve adds no committed physical RAM and keeps
//! `cargo:rustc-link-arg-bins` immune to external `RUSTFLAGS` overrides.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
            Ok("msvc") => println!("cargo:rustc-link-arg-bins=/STACK:8388608"),
            Ok("gnu") => println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608"),
            _ => {}
        }
    }
}
