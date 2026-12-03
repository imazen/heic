# Native Pulse contract check

This standalone Cargo workspace runs the root `tests/pulse_progress.rs`
against the same zencodec and zenpixels revisions as HEIC. It also checks
that a separate consumer can select a single shared codec dependency graph.

From the repository root, run `just pulse-contract-check`.
