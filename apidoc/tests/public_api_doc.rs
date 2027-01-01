//! Public-API surface snapshots for the PARENT workspace (docs/public-api/).
//! Shared implementation + format docs: the `zenutils-apidoc` crate.
#[test]
fn public_api_surface_docs_are_current() {
    zenutils_apidoc::ApiDoc::new()
        .workspace_dir("..")
        // Add the portable Rust backend to the default features so the
        // baseline compiles on every host.
        .base_features("heic", "backend-rust")
        // `forbid-software-backend` overrides `backend-rust` at compile time
        // and adds no public items of its own.
        .exclude_features("heic", ["forbid-software-backend"])
        .run();
}
