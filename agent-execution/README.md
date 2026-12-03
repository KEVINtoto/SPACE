# Agent execution for SPACE

This Cargo workspace contains the shared Agent tool inputs, result envelopes
and lifecycle states described in the [implementation plan](../implementation_plan.md).

From this directory, test the workspace and verify the generated schemas.

```sh
cargo test --workspace --locked
cargo run -p agent-tool-gateway --bin export-schemas --locked -- --check
```

Run the exporter without `--check` to regenerate the four schemas in `schemas/`.
