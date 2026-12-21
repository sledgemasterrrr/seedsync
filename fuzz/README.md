# Fuzzing

Coverage-guided fuzz targets for every parser that reads data SeedSync does
not control: what the seedbox prints, lftp's status files, and the files of a
SeedSync v0.8.6 install. They run nightly in CI (`.github/workflows/fuzz.yml`)
and briefly on every pull request.

| Target | What it feeds |
| --- | --- |
| `scan_output` | seedbox scan output in both formats, then building the file tree |
| `legacy_settings` | a v0.8.6 `settings.cfg`; also checks the password never appears in a warning |
| `legacy_persist` | v0.8.6 `controller.persist` and `autoqueue.persist` |
| `pget_status` | lftp `.lftp-pget-status` files, as the local scan and the built-in downloader read them |
| `pattern` | auto-queue patterns matched against names |
| `settings_values` | setting values as typed in the web UI |

Run one (needs a nightly toolchain and `cargo install cargo-fuzz`):

```sh
cargo +nightly fuzz run -s none pget_status -- -max_total_time=300
```

`-s none` turns off AddressSanitizer: the code is safe Rust
(`unsafe_code = "forbid"`), so the sanitizer only slows the run down.
cargo-fuzz builds with `--cfg fuzzing`, which exposes the private parsers
through `#[cfg(fuzzing)]` modules; normal builds don't contain them.

Fast property tests for the same parsers run on stable with `cargo test`
(the `prop_tests` modules). Set `PROPTEST_CASES` for a longer run.
