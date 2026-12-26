# Repository Guidelines

## Project Structure

Typometer measures typing latency from a simulated keypress to the first captured frame showing the period. `src/main.rs` handles startup and CLI arguments. The desktop interface lives in `src/gui.rs`.

Keep measurement and cleanup logic in `src/benchmark.rs` and glyph detection in `src/vision.rs`. Use `src/session.rs` for session management and `src/results.rs` for statistics and CSV/JSON output. Put system API calls in `src/wayland/`, `src/x11/`, or `src/windows/` behind the shared capture and input interfaces.

## Build and Run

Use stable Rust with `rustfmt`. On Linux, install the native dependencies listed under Build in `README.md`. Run these commands from the repository root.

- `cargo build --release --locked` builds an optimized executable using `Cargo.lock`.
- `cargo run --release --locked -- gui` opens the desktop interface.
- `cargo run --locked -- probe --seconds 5` reports screen capture timing.

For a manual latency run, focus a disposable editor line during the countdown. Keep the caret at the end while Typometer types and removes periods.

## Coding Style and Naming

Follow Rust 2024 conventions. Use four-space indentation, `snake_case` for modules and functions, `UpperCamelCase` for types, and `SCREAMING_SNAKE_CASE` for constants. Run `cargo fmt --all` to format changes and `cargo fmt --all -- --check` to reproduce the CI formatting check.

## Testing

Run `cargo test --locked` before submitting. CI runs the suite on Linux and Windows and checks X11 capture under Xvfb on Linux.

Add Rust `#[test]` functions to the relevant module’s `#[cfg(test)] mod tests`. Name tests after observable behavior, such as `finds_dots_in_light_and_dark_themes`.

For vision changes, run `cargo test --locked upstream_editor_screenshots -- --nocapture` to see results for each editor. The regression test in `src/vision/upstream_tests.rs` reads screenshot sets from `tests/fixtures/upstream/metrics/`. Each set contains the initial screen (`1.png`), five calibration periods (`2.png`), and a long sequence (`3.png`).

## Commits and Pull Requests

Use short, imperative commit subjects such as `Adapt Wayland capture to PipeWire 0.9`. Release commits follow `Release Typometer vX.Y.Z`.

In pull requests, describe the behavior change, link related issues, and list the commands and platforms tested. Include a screenshot for visible GUI changes.
