fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(heic_wasi_threads)");

    // Stable rustc exposes the same target cfgs for both Preview 1 targets.
    if std::env::var("TARGET").as_deref() == Ok("wasm32-wasip1-threads") {
        println!("cargo::rustc-cfg=heic_wasi_threads");
    }
}
