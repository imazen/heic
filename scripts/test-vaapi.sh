#!/usr/bin/env bash
set -euo pipefail

export HEIC_VAAPI_HW=1
cargo test --release --features backend-rust,backend-vaapi,std,parallel \
    --test backend_dispatch vaapi_ -- --nocapture --test-threads=1
