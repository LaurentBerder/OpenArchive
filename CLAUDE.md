# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

OpenArchive is a pure-Rust (edition 2024, no C/C++ deps) archive manager for Windows x86_64: a 7-Zip–compatible CLI plus an eframe/egui file-manager GUI. Formats: `.7z`, `.zip`, `.tar`, `.tar.gz`, `.tar.bz2`, `.tar.xz`.

## Commands

```powershell
cargo build --release                 # target/release/openarchive.exe (CLI) + openarchive-gui.exe (windowless launcher)
cargo test                            # unit tests (in-module) + tests/cli_tests.rs
cargo test --lib <name>               # one unit test, e.g. cargo test --lib existing_files_follow_the_overwrite_mode
cargo test --test cli_tests <name>    # one integration test, e.g. test_roundtrip_7z
cargo clippy --all-targets -- -D warnings   # clean; keep it that way
.\build-msi.ps1                       # MSI via cargo-wix + local wix314-tools/ -> target\wix\*.msi

# Allocation profiling (ignored test, global counters, must run alone):
cargo test --release --test alloc_profile -- --ignored --nocapture --test-threads=1
```

`cargo fmt` is not applied repo-wide (`main` differs from rustfmt in a few hundred places): format only the code you touch, and don't reformat unrelated code in a PR.

Env vars that force code paths in tests: `OPENARCHIVE_ZIP_BATCH_BYTES` (small values push zip creation onto the parallel and temp-spill batch paths), `OPENARCHIVE_MMAP_THRESHOLD_MB` (`0` disables memory-mapped reads).

`tests/cli_tests.rs` drives the built binary through `env!("CARGO_BIN_EXE_openarchive")` and inspects 7z internals with `sevenz_rust2::Archive` (e.g. checking LZMA2 coder properties to prove `-mx`/`-md` reach the encoder). It creates its fixtures in relative directories under the working directory.

After GUI changes, rebuild `target/release` — the GUI is tested manually from the release build.

## Architecture

- **Binaries**: `src/main.rs` is the CLI (and also launches the GUI via `gui` / no args); `src/bin/openarchive-gui.rs` is a `windows_subsystem = "windows"` wrapper that just calls `gui::run_gui`. Both use the library crate (`src/lib.rs`: `cli`, `core`, `formats`, `gui`, and the Windows-only `drag_out`).
- **`cli.rs`** hand-parses 7-Zip-style args (`a/x/e/l/t`, `-o{dir}`, `-p{pw}`, `-mx=`, `-md=`, `-ms=`, `-mmt=`, `-r`/`-r-`, `-y`, `-ao{a|s|u}`) into `CliArgs`. `main.rs` mimics 7-Zip output and exit codes: 1 = warning/usage, 2 = fatal, 255 = user quit at overwrite prompt.
- **`core/`** holds format-independent pieces:
  - `ArchiveReader` (`list` / `extract` / `test`) and `ArchiveWriter` (`create`) traits, `CompressionOptions`, `ExtractOptions`, `ArchiveFormat`.
  - `ArchiveFormat::detect` (content first, then name — for opening) vs `from_path` (name decides — for creating).
  - `filter::EntryFilter` (7-Zip wildcards, `-r` semantics, case-insensitive on Windows only), `inputs::expand` (wildcard expansion of files to add, since the Windows shell doesn't).
  - `paths::entry_target` / `sanitize_entry_name`: **every** extracted entry name must go through these (zip-slip / drive-prefix / NUL protection).
  - `conflict::Conflicts`: shared (`Arc`) overwrite policy deciding each existing file once across planning passes and threads; interactive via a `Prompter` (terminal in `main.rs`, dialog in the GUI). `Decision::Abort` surfaces as the `Aborted` marker error.
  - `progress::Progress`: byte counters + cancellation; cancel surfaces as the `Cancelled` marker error.
  - `io.rs`: all extracted files are written through `copy_to_file` / `write_buffer`, which tag write failures as `WriteError`, remove partial files, and set the entry's modification date once the content is written. Folder dates are collected while planning (`DirDates`) and applied at the end, deepest first. Any new extraction path must pass the entry's date and apply `DirDates`. Large inputs are memory-mapped on Windows only (a file truncated while mapped would SIGBUS on Unix), falling back to normal reads if mapping fails.
- **Dates**: zip stores MS-DOS time with no time zone and is read and written as local time (as 7-Zip does); 7z stores Windows file times; TAR stores Unix seconds. `ArchiveEntry::modified` is UTC.
- **`formats/`**: one handler per family (`sevenz.rs`, `zip.rs`, `tar.rs` covering all tar variants; `stream_compress.rs` does block-parallel gzip/bzip2 as concatenated members). `formats/mod.rs` dispatches with `get_reader` / `create_archive_from`.
- **Error classification** (`formats/mod.rs`): `password_problem`, `is_cancelled`, `is_aborted`, `write_error` search the whole `anyhow` chain *including payloads inside `io::Error`*. This matters because sevenz-rust2 reports any I/O error during an encrypted read as `MaybeBadPassword`; marker types (`Cancelled`, `Aborted`, `WriteError`) are wrapped in `io::Error` so they survive the library and are checked before the password classification. Preserve this when adding error paths.
- **Multithreading** (`-mmt`, default = all CPUs via `thread_count()`): 7z compresses solid blocks concurrently and decodes independent blocks in parallel with a single writer thread (concurrent file writes are slow on Windows with real-time AV); memory is bounded by byte budgets (constants at the top of `sevenz.rs`). Format tests typically loop over `threads in [1, 4]` and every format, since the single- and multi-threaded paths differ.
- **GUI (`gui.rs`)**: single `OpenArchiveGui` eframe app navigating disk and archive contents. Long archive operations run on a spawned thread and report back over an `mpsc` channel (`RunningOp`), with `Progress` for the bar/cancel; password and conflict prompts are modal state on the app. Unit tests in the same file drive the app state directly; pointer gestures are tested by replaying `PointerFrame` sequences through `update_rubber_band`.
- **Drag-out (`drag_out.rs`, Windows)**: an OLE data object (`CF_HDROP` of paths in `%TEMP%\OpenArchive\drag\…` that don't exist yet) and drop source, built with `windows` 0.58 `#[implement]` (which also needs `windows-core` as a direct dependency). `DoDragDrop` runs a modal loop on the UI thread, so egui doesn't repaint during the drag; the items are extracted in `QueryContinueDrag` when the button is released over a target that accepts files, then the drop goes ahead and Explorer copies them. The gesture: a press on an already selected archive row starts a drag-out, any other press a rubber band. The real drag can only be checked by hand.

## Conventions

- Every PR adds an entry to `CHANGELOG.md` under `## [Unreleased]` (Keep a Changelog format).
- Code comments and test section headers reference past `OA-n` tickets (e.g. `// ── Existing files (OA-9) ──`); the tracker itself is not in the repo.
