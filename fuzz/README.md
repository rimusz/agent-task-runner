# atr fuzz targets

cargo-fuzz targets for the parsers that read text atr does not write (#557).
They are not built by `cargo build` or `cargo test` at the repo root and CI
does not run them. The property tests in `src/parser_props.rs` cover the same
parsers on every `cargo test`.

| Target | What it feeds |
|--------|---------------|
| `verdict` | an agent's final answer: the proof lane `VERDICT:` line, the review lane comment, the proof result, the driver review JSON, the proof credit file |
| `provider_stream` | provider stdout (JSONL events); the first byte picks the provider kind |
| `labels` | GitHub labels (one per line) and comma-separated label settings |
| `config` | `config.toml` text, durations and sizes |

The targets call `atr::fuzz_api` (`src/fuzz_api.rs`), which exists only when
the crate is built with `--cfg fuzzing`, as `cargo fuzz` does.

## Run

Needs a nightly toolchain and cargo-fuzz:

```sh
cargo install cargo-fuzz
cargo +nightly fuzz list
cargo +nightly fuzz run verdict -- -max_total_time=60
```

A crash is saved under `fuzz/artifacts/<target>/`. Reproduce it with
`cargo +nightly fuzz run <target> <file>`, fix the parser, and add the input
as a unit test or a property next to it.
