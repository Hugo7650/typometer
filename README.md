# Typometer

Typometer measures typing latency in text editors on Linux and Windows. It provides a command-line interface and a CPUI desktop GUI. The measurement is the time from submitting a simulated period key to the first captured frame that confirms the period appeared. It includes the effects of desktop composition and screen capture.

## Project layout

- `src/benchmark.rs`: calibration, per-key measurement, and automatic cleanup.
- `src/vision.rs`: test-line calibration and period recognition.
- `src/capture.rs`, `src/input.rs`, and `src/interaction.rs`: shared capture, input, and interaction interfaces.
- `src/wayland/`: Wayland screen capture and remote keyboard input.
- `src/x11/`: X11 screen capture, monitor selection, and keyboard input.
- `src/windows/`: Windows screen capture, keyboard input, and foreground application detection.
- `src/gui.rs`: CPUI desktop interface; `src/main.rs`: CLI arguments and program entry point.
- `src/session.rs` and `src/results.rs`: measurement sessions, statistics, and CSV/JSON output.

Platform-specific code is selected through the `platform` module. New measurement logic should go in shared modules; system API calls belong in the matching platform directory.

## Releases

Download the latest release from [GitHub Releases](https://github.com/Hugo7650/typometer/releases/latest). Linux x86_64 and Windows x64 archives contain the Typometer executable and this project's source code, manifest, and lockfile.

## Build

### Linux

Install Rust/Cargo, a C compiler, pkg-config, and the Clang, PipeWire, Fontconfig, and xkbcommon development libraries. For example, on Debian or Ubuntu:

```bash
sudo apt install build-essential pkg-config clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev libfontconfig1-dev libxkbcommon-dev
cargo build --release --locked
```

Typometer selects the backend from `XDG_SESSION_TYPE`. If the session type is unspecified, it uses X11 when `DISPLAY` is set and no Wayland socket is configured.

- **Wayland** requires PipeWire and an XDG Desktop Portal backend with ScreenCast and RemoteDesktop keyboard input.
- **X11** requires access to the X display and an X server with XTEST and XKEYBOARD for measurement. On Debian or Ubuntu, install the X11 runtime libraries with `sudo apt install libxcb1 libxkbcommon-x11-0`.

### Windows

Supported systems are Windows 10 version 1703 and later, and Windows 11. Release builds target x64. Building from source requires the Rust toolchain and a compatible linker, such as the MSVC toolchain with Visual Studio Build Tools.

```powershell
cargo build --release --locked
```

Typometer uses `SendInput` for keyboard input and prefers DXGI Desktop Duplication for screen capture. DXGI waits for desktop updates and copies only the test area after calibration. Typometer falls back to GDI if DXGI cannot start, including on rotated displays. Set `TYPOMETER_WINDOWS_GDI=1` to use GDI. Run the tool and editor as a regular user in a separate PowerShell, Command Prompt, or Windows Terminal window. Switch to the editor during the countdown; Typometer stops sending keys if focus or the target display changes.

```powershell
.\typometer.exe run
.\typometer.exe probe --seconds 3 --snapshot display.png
```

`run` captures the display containing the editor. `probe` captures the display under the mouse pointer. Windows timestamps each frame when the captured pixels are ready for CPU reads. The probe and measurement JSON identify the backend actually used.

With `--seconds` (1–60), the probe measures capture FPS, frame intervals, and read times from a one-pixel region. The optional snapshot still contains the initial full-monitor frame.

Use `.\typometer.exe probe --compare --seconds 3` to compare `BitBlt` and `GetPixel` at the same screen pixel. Both methods use the same 0.5 ms target interval. The report compares FPS and frame and read timings, and shows `BitBlt` and `GdiFlush` call times separately. It then measures DXGI Desktop Duplication when available. Keep the display visibly changing throughout the comparison to exercise DXGI delivery.

GDI targets a 0.5 ms capture interval after calibration narrows capture to the test line. The actual rate depends on the cost of the GDI read and how the operating system schedules the capture thread.

## CPUI desktop GUI

Every build includes the GUI. Run the program directly or use the `gui` subcommand to open the interface.

```bash
cargo run --release --locked -- gui
```

Release builds use ThinLTO, one codegen unit, and stripped symbols to reduce binary size. CPUI draws the interface on the CPU.

For the Windows release package, double-click `typometer.exe` or run `.\typometer.exe gui` from a terminal. On Linux, the GUI supports measurement on both X11 and Wayland.

The GUI lets you set the sample count and delay between key presses and shows latency as it is measured. The countdown is fixed at three seconds. The window's content scrolls vertically when it is too short. Each completed run is added to an in-memory history table; selecting a row changes the chart and summary, and history is cleared when the program exits. The program-name field applies to the next run, so selecting a history row does not rename it. Windows and X11 automatically identify the foreground editor when possible. X11 uses the editor window’s `WM_CLASS` property. You can enter a name manually or select **Auto-detect** to clear it. On Wayland, enter the program name manually. Results stay in the GUI unless you choose an output location, in which case the GUI writes a CSV and a matching JSON file. `Clear` removes the selected output location.

The latency-by-sample chart marks the display refresh period and measured capture period, with their rates and millisecond intervals. Windows and X11 report the target monitor's current mode rate when available. Wayland reports the PipeWire-negotiated stream rate, which may differ from the instantaneous rate of a variable-refresh-rate display. Capture rate is smoothed from the latest 120 delivered-frame intervals. Bar widths and gaps stay aligned to the current window's physical-pixel grid. If there are more samples than fit on screen, scroll horizontally to view the full series; the y-axis stays fixed and the chart follows the newest sample while measuring.

Before the countdown ends, switch to the editor. Canceling or closing the measurement window stops key input. If an output location was selected, already captured samples are saved. When the GUI regains focus, Typometer stops sending measurement keys to itself.

After a failed GUI measurement, use **Save diagnostics…** in the error panel to save a ZIP archive. It contains the error, measurement settings and environment, any recorded samples, and the available calibration and final capture frames as grayscale PNGs. The ZIP can contain content from the selected display. Review it before sharing.

## Measure

Use a disposable editor line or integrated-terminal prompt. Keep the caret at the end of the line throughout the run. Existing text and periods can stay on the line. Use a monospaced font and solid background, and turn off input-method composition, wrapping, and smart punctuation. Dismiss completion lists or overlays that cover the test line. Modal editors such as Vim must be in insert mode. On Linux, start the CLI with this command.

```bash
target/release/typometer run
```

Wayland asks for permission to capture the display and send keyboard input. Confirm in the terminal, then switch to the target editor or integrated terminal before the countdown ends and keep it focused. X11 stops sending keys if the editor loses focus or its geometry changes. Typometer enters five periods and searches a local part of the frame for their glyphs to locate the test line. After calibration and each measurement batch, it sends one Backspace per period entered in that batch, then checks that all those periods have disappeared. If the screen changes, capture times out, or the session is revoked, Typometer stops sending keys; test characters may remain. If calibration fails and leaves periods behind, use a new blank line or terminal rather than deleting them by hand. Wayland Portal keyboard input goes to the currently focused window, so keep the target focused during measurement.

Measurement uses the visible period glyphs. During cleanup, Typometer accepts a test region that exactly matches the pre-calibration image or waits for the background at the removed periods' positions to become visible. An overlay that obscures the test region can cause cleanup to time out. Moving the caret while the same row of periods remains visible can send Backspace to the new insertion point.

Use `--no-cleanup` in the CLI or clear **Automatically remove test periods** in the GUI to append all samples after the five calibration periods without sending Backspace. Leave enough room for calibration, warmup, and measured samples on one line. If the available space runs out, Typometer saves the samples it has already measured when an output file is configured.

In VS Code, if periods open a completion popup over the test line, switch the file's language mode to Plain Text or set `editor.suggestOnTriggerCharacters` to `false`. Keep the caret at the end of the line during calibration.

If other applications frequently change on screen, restrict calibration to a region of interest (ROI). ROI coordinates are `x,y,width,height` in captured-frame pixels, relative to its top-left corner. On X11, `run` selects the monitor with the largest overlap with the editor window, and `probe` selects the monitor under the pointer. Use `probe` on the target monitor to check frame dimensions and optionally save a PNG for choosing the ROI.

```bash
target/release/typometer probe --snapshot display.png
target/release/typometer run --roi 120,200,800,40 --count 100 --output editor.csv
```

Results are saved as CSV and a matching JSON file. If either filename already exists, Typometer chooses the next available numbered name, such as `editor-1.csv` and `editor-1.json`. Three warmup samples are recorded separately by default. Statistics use valid measured samples, and the failure rate uses all attempted measured samples. Timeouts, revoked permissions, and capture errors preserve recorded samples. Timeout messages distinguish between receiving no new frame after a key and receiving frames that did not confirm the period; the latter reports how many frames were checked and unmatched.

`--interval-ms` sets the minimum pause after detecting a period, including between batches. Cleanup counts toward that pause. In the CSV, `interval_ns` measures the time between successive sample key submissions, including warmup and batch transitions.

Measurement JSON schema 4 records `typometer_version`, `auto_cleanup`, and the actual `time_basis`. On Wayland, `memory_type` identifies the first delivered buffer as `dmabuf-linear` or `shared-memory`. Other backends and runs that receive no PipeWire frame report `null`.

Capture probes count all frames received during the observation window. Frame and source intervals require two consecutive frames within that window.

### X11 capture diagnostics

`typometer probe --seconds 5` reports the polling rate and frame read time for a one-pixel region after the initial monitor snapshot. X11 aims for a 0.5 ms interval after narrowing capture to the test line or probe region. Before narrowing, the interval is 8 ms to limit the cost of large reads. X11 timestamps each frame when the GetImage reply is available. The polling rate and the monitor refresh rate are measured separately.

### Wayland capture diagnostics

Run `target/release/typometer probe --compare --seconds 3` to compare linear DMA-BUF and shared memory sequentially on the same display, with a single screen authorization. Keep the display visibly changing throughout. Each run prints the negotiated rate, delivered FPS, read time, and source PTS intervals. If linear DMA-BUF is unavailable, the command reports the reason and still measures shared memory. This mode explicitly tries both methods regardless of `TYPOMETER_PIPEWIRE_SHM`.

Use the capture-only probe to compare frame delivery while the selected display is visibly changing during both runs.

```bash
target/release/typometer probe --seconds 5
TYPOMETER_PIPEWIRE_SHM=1 target/release/typometer probe --seconds 5
```

Typometer prefers linear DMA-BUF when the compositor supports it and falls back to shared memory during stream setup. The environment variable forces shared memory for either the probe or a measurement. Typometer requests low scheduling latency from PipeWire and offers higher frame rates first when the compositor allows negotiation. The probe prints the negotiated rate and maximum, delivered FPS, PipeWire source PTS intervals, and frame-ready intervals. A variable-rate stream may report `0/1` for its nominal rate. Some compositors deliver frames only when the display changes.

CSV exports include `source_pts_ns`, `source_gap_ns`, and `capture_dequeue_monotonic_ns` for Wayland confirmation frames with valid source timestamps. Compare `source_gap_ns` with `capture_gap_ns` to distinguish slow frame production from delayed delivery. Subtract the two absolute timestamps only when the producer uses the same monotonic clock. The latency measurement uses the dequeue timestamp for shared memory and waits for the DMA-BUF to become safe to read before timestamping it.

## Screenshot regression

The repository includes 37 screenshot sets from Pavel Fatin's Typometer at commit `2084acfec845fdb3042f0155adffd88f14117c00`, plus two VS Code sets supplied for this project. The upstream license is included with the fixtures. [Fixtures](tests/fixtures/upstream) · [Upstream screenshots](https://github.com/pavelfatin/typometer/tree/2084acfec845fdb3042f0155adffd88f14117c00/src/test/resources/metrics)

Run the screenshot regression on its own with this command.

```bash
cargo test --locked upstream_editor_screenshots -- --nocapture
```

The test calibrates against the original and five-period screenshots, checks calibration with prefixes reconstructed from those screenshots, and tracks 70 periods in the long-sequence screenshot for each editor.

## Development checks

Install the Rust stable toolchain and `rustfmt`, then run the format check and test suite.

```bash
cargo fmt --all -- --check
cargo test --locked
```

GitHub Actions checks Rust formatting and runs the test suite on Linux and Windows.
