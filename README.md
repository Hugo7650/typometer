# Typometer

Typometer measures typing latency in text editors on Linux and Windows. It provides a command-line interface and a CPUI desktop GUI. The measurement is the time from submitting a simulated period key to the first captured frame that confirms the period appeared. It includes the effects of desktop composition and screen capture.

## Project layout

- `src/benchmark.rs`: calibration, per-key measurement, and automatic cleanup.
- `src/vision.rs`: test-line detection, period recognition, and caret-style handling.
- `src/capture.rs`, `src/input.rs`, and `src/interaction.rs`: shared capture, input, and interaction interfaces.
- `src/wayland/`: Wayland screen capture and remote keyboard input.
- `src/windows/`: Windows screen capture, keyboard input, and foreground application detection.
- `src/gui.rs`: CPUI desktop interface; `src/main.rs`: CLI arguments and program entry point.
- `src/session.rs` and `src/results.rs`: measurement sessions, statistics, and CSV/JSON output.

Platform-specific code is selected through the `platform` module. New measurement logic should go in shared modules; system API calls belong in the matching platform directory.

## Releases

Download the latest release from [GitHub Releases](https://github.com/Hugo7650/typometer/releases/latest). Linux x86_64 and Windows x64 archives contain the Typometer executable and this project's source code, manifest, and lockfile.

## Build

### Linux (Wayland)

Install Rust/Cargo, a C compiler, pkg-config, Clang development files, and PipeWire development headers. For example, on Debian or Ubuntu:

```bash
sudo apt install build-essential pkg-config clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev libxkbcommon0
cargo build --release --locked
```

At runtime, Typometer needs a Wayland desktop, PipeWire, and an XDG Desktop Portal backend that supports both ScreenCast and RemoteDesktop keyboard input. GNOME and KDE Plasma are the initial validation targets.

### Windows

Supported systems are Windows 10 version 1703 and later, and Windows 11. Release builds target x64. Building from source requires the Rust toolchain and a compatible linker, such as the MSVC toolchain with Visual Studio Build Tools.

```powershell
cargo build --release --locked
```

Typometer uses `SendInput` for keyboard input and GDI for screen capture. Run the tool and editor as a regular user in a separate PowerShell, Command Prompt, or Windows Terminal window. Switch to the editor during the countdown; Typometer stops sending keys if focus or the target display changes.

```powershell
.\typometer.exe run
.\typometer.exe probe --snapshot display.png
```

`run` captures the display containing the editor. `probe` captures the display under the mouse pointer. If you pass `--roi`, use physical-pixel coordinates relative to the target display's top-left corner, and use the same display for probing and measuring. Windows records when the GDI copy completes; Wayland records when a PipeWire frame is read, so account for the different capture paths when comparing platforms.

## CPUI desktop GUI

Build with the `gui` feature. Run the program directly or use the `gui` subcommand to open the interface:

```bash
cargo build --release --locked --features gui
cargo run --release --locked --features gui -- gui
```

Release builds use ThinLTO, one codegen unit, and stripped symbols to reduce binary size. CPUI draws the interface on the CPU. Linux GUI builds support both X11 and Wayland.

For the Windows release package, double-click `typometer.exe` or run `.\typometer.exe gui` from a terminal. Linux GUI builds also need the Fontconfig and xkbcommon development libraries, such as `libfontconfig1-dev` and `libxkbcommon-dev` on Debian/Ubuntu. The GUI runs on X11 or Wayland; measuring on Wayland still requires a desktop portal session with screen and input permissions.

The GUI lets you set the sample count and delay between key presses and shows latency as it is measured. The countdown is fixed at three seconds. The window's content scrolls vertically when it is too short. Each completed run is added to an in-memory history table; selecting a row changes the chart and summary, and history is cleared when the program exits. The program-name field applies to the next run, so selecting a history row does not rename it. Windows tries to detect the foreground editor process name; you can also enter a name manually. Linux currently uses manual entry because Wayland has no general API for querying the active application. Results stay in the GUI unless you choose an output location, in which case the GUI writes a CSV and a matching JSON file. `Clear` removes the selected output location.

The latency-by-sample chart marks the display refresh period and measured capture period, with their rates and millisecond intervals. On Windows, the display rate comes from the target monitor's current mode. On Linux, it comes from the PipeWire-negotiated stream rate. Capture rate is smoothed from the latest 120 delivered-frame intervals. PipeWire's negotiated rate may differ from the instantaneous rate of a variable-refresh-rate display. Bar widths and gaps stay aligned to the current window's physical-pixel grid. If there are more samples than fit on screen, scroll horizontally to view the full series; the y-axis stays fixed and the chart follows the newest sample while measuring.

Before the countdown ends, switch to the editor. Canceling or closing the measurement window stops key input. If an output location was selected, already captured samples are saved. When the GUI regains focus, Typometer stops sending measurement keys to itself.

## Measure

Use a disposable editor line or integrated-terminal prompt and place the caret at the end of the line. Existing text and periods can stay on the line. Use a monospaced font and solid background, and turn off input-method composition, wrapping, and smart punctuation. Dismiss completion lists or overlays that cover the test line. Thin carets and common solid block carets are supported, including blinking and steady styles. Modal editors such as Vim must be in insert mode. In a Wayland session, start the CLI with:

```bash
target/release/typometer run
```

Wayland asks for permission to capture the display and send keyboard input. Confirm in the terminal, then switch to the target editor or integrated terminal before the countdown ends and keep it focused. Typometer enters five periods and searches a local part of the frame for their glyphs to locate the test line. After calibration and each measurement batch, it sends Backspace one key at a time and confirms that each last test period disappears before continuing. If the screen changes, capture times out, or the session is revoked, Typometer stops sending keys; test characters may remain. If calibration fails and leaves periods behind, use a new blank line or terminal rather than deleting them by hand. Wayland Portal keyboard input goes to the currently focused window, so keep the target focused during measurement.

In VS Code, if periods open a completion popup over the test line, switch the file's language mode to Plain Text or set `editor.suggestOnTriggerCharacters` to `false`. Keep the caret at the end of the line during calibration.

If other applications frequently change on screen, restrict calibration to a region of interest (ROI). ROI coordinates are `x,y,width,height` in captured-frame pixels. Use `probe` to check frame dimensions and optionally save a PNG for choosing the ROI.

```bash
target/release/typometer probe --snapshot display.png
target/release/typometer run --roi 120,200,800,40 --count 100 --output editor.csv
```

Results are saved as CSV and a matching JSON file. If either filename already exists, Typometer chooses the next available numbered name, such as `editor-1.csv` and `editor-1.json`. Three warmup samples are recorded separately by default. Statistics use valid measured samples, and the failure rate uses all attempted measured samples. Timeouts, revoked permissions, and capture errors preserve recorded samples. Timeout messages distinguish between receiving no new frame after a key and receiving frames that did not confirm the period; the latter reports how many frames were checked and unmatched.

## Upstream screenshot regression

The regression test uses metric screenshots from [pavelfatin/typometer](https://github.com/pavelfatin/typometer/tree/2084acfec845fdb3042f0155adffd88f14117c00/src/test/resources/metrics), pinned to commit `2084acfec845fdb3042f0155adffd88f14117c00`. From this project's directory, run:

```bash
TYPOMETER_UPSTREAM=/path/to/upstream/typometer \
  cargo test --release --locked upstream_editor_screenshots -- --ignored --nocapture
```

The test reads the original, five-period, and long-sequence screenshots for each case. It checks five-period calibration and recognition of the following 70 periods, reconstructs intermediate frames from the upstream pixels, and verifies the key-by-key sequence. The test uses a local upstream checkout; screenshots remain in that checkout.

## Development checks

Install the Rust stable toolchain and `rustfmt`, then run the format and platform build checks:

```bash
cargo fmt --all -- --check
cargo check --locked
cargo check --locked --features gui
```

Linux GUI builds also require the Fontconfig and xkbcommon development libraries listed above. GitHub Actions checks CLI and GUI compilation on Linux and Windows and checks Rust formatting.
