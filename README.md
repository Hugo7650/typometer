# Typometer

一个用于测量 Linux 和 Windows 文本编辑器输入延迟的 Rust 工具，提供命令行和 CPUI 桌面界面。它记录从提交模拟句点按键，到采集画面首次确认句点出现的时间。该读数包含桌面合成与画面采集的影响。

## 项目结构

- `src/benchmark.rs`：校准、逐键测量和自动清理流程。
- `src/vision.rs`：测试行定位、句点识别和光标样式处理。
- `src/capture.rs`、`src/input.rs`、`src/interaction.rs`：平台无关的采集、输入和交互接口。
- `src/wayland/`：Wayland 屏幕采集与远程键盘输入。
- `src/windows/`：Windows 屏幕采集、输入和前台应用识别。
- `src/gui.rs`：CPUI 桌面界面；`src/main.rs`：CLI 参数及程序入口。
- `src/session.rs`、`src/results.rs`：测量会话、统计和 CSV/JSON 输出。

平台相关代码通过 `platform` 模块选择；新测量逻辑应放在共享模块中，只有调用系统 API 的部分进入对应平台目录。

## 构建

### Linux Wayland

需要 Rust/Cargo、C 编译器、pkg-config、Clang 开发库以及 PipeWire 开发头文件。例如在 Debian 或 Ubuntu 上：

```bash
sudo apt install build-essential pkg-config clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev libxkbcommon0
cargo build --release --locked
```

运行时需要 Wayland 桌面、PipeWire，以及同时支持 ScreenCast 和 RemoteDesktop 键盘输入的 XDG Desktop Portal 后端。GNOME 和 KDE Plasma 是首版的验证目标。

### Windows

支持目标为 Windows 10 1703 及更新版本和 Windows 11，发布包为 x64。预编译版可以直接运行。源码构建需要 Windows 上的 Rust 工具链和配套链接器，例如 MSVC 工具链与 Visual Studio Build Tools。

```powershell
cargo build --release --locked
```

Windows 使用 SendInput 发送按键并用 GDI 读取屏幕。请在独立的 PowerShell、命令提示符或 Windows Terminal 中启动，以普通用户运行工具和编辑器。在倒计时内切到单独的编辑器窗口，焦点或显示器改变时程序会停止发送按键。

```powershell
.\typometer.exe run
.\typometer.exe probe --snapshot display.png
```

`run` 采集编辑器所在显示器，`probe` 采集鼠标指针所在显示器。若需要手动指定 `--roi`，请使用目标显示器左上角为原点的物理像素坐标，确保探查和测量的是同一块屏幕。Windows 记录 GDI 拷贝完成时间，Wayland 记录 PipeWire 帧读取时间；跨平台比较时要考虑两种采集路径的影响。

## CPUI 桌面界面

用 `gui` 功能构建。直接运行程序或使用 `gui` 子命令即可打开界面：

```bash
cargo build --release --locked --features gui
cargo run --release --locked --features gui -- gui
```

Release 构建启用 ThinLTO、单个代码生成单元和符号剥离，减小发布文件体积。CPUI 使用 CPU 绘制界面；Linux 桌面构建支持 X11 和 Wayland。

在 Windows 的预编译 GUI 包中，直接打开 `typometer.exe`，或在终端运行 `.\typometer.exe gui`。Linux GUI 源码构建需要 Fontconfig 和 xkbcommon 开发库，例如 Debian/Ubuntu 上的 `libfontconfig1-dev` 和 `libxkbcommon-dev`。GUI 可在 X11 或 Wayland 桌面运行；Wayland 测量仍需要带输入和屏幕授权的桌面门户会话。

界面可以设置样本数和逐键等待时间，并实时查看延迟；倒计时固定为 3 秒。窗口高度不足时可纵向滚动。每次完成的测量会加入内存中的历史表，点击记录可切换图表和统计摘要；历史仅保留到程序退出。程序名输入用于下一次测量，选择历史记录只切换图表，不会改写其名称。Windows 会尽力识别前台编辑器进程名；程序名也可手动填写。Linux GUI 当前使用手动填写；Wayland 不提供通用的活动应用查询。结果文件默认留空，统计和图表直接显示在界面中。测量前使用「Choose location」选择输出位置后，程序才会生成 CSV 和同名 JSON。「Clear」可取消保存设置。

Latency by sample 图表会叠加屏幕刷新周期与实测截屏周期的参考线，并显示两者的频率和毫秒间隔。Windows 屏幕频率取目标显示器当前模式，Linux 取 PipeWire 协商的屏幕流频率；截屏频率按最近 120 个送达帧间隔平滑估算。PipeWire 的协商值可能与可变刷新率屏幕的瞬时刷新率不同。柱宽和间隔按当前窗口的物理像素网格保持一致；样本超过可视范围时可横向滚动查看全部数据，纵轴保持固定，测量中会跟随最新样本。界面顶部不再显示重复的窗口标题和平台文字。

开始后，在倒计时结束前切到编辑器。按下取消或关闭测量窗口时，程序会停止发键。如果已选定输出位置，也会保存已捕获的样本。界面恢复焦点后，程序会停止向自身发送测量键。

## 测量

在可丢弃的编辑器文本行或集成终端提示符里，把光标放在行末。行里可以保留原有文字和句点。使用等宽字体和纯色背景，关闭输入法组合、自动换行与智能标点。若建议列表或悬浮层覆盖测试行，请关闭这些浮层。支持细光标和常见的实心方块光标，包括闪烁和常亮样式。Vim 等模态编辑器需要处于插入模式。在 Wayland 会话中运行：

```bash
target/release/typometer run
```

Wayland 会提示授权显示器和键盘输入。在终端确认后，在倒计时结束前切到目标编辑器或集成终端并保持焦点。程序逐步输入五个句点，在局部画面中寻找连续出现的字形，自动定位测量区域。校准和每个测量批次结束后，程序逐次发送退格，并在每一步确认只有最后一个测试句点消失，随后自动继续下一批。遇到画面变化、超时或会话撤销时停止发送键，可能留下未清除的测试字符。若校准失败后留下句点，请改用新的空行或新建一个集成终端，不要手动退格。Wayland Portal 的键盘输入发往当前获得焦点的窗口，测量期间保持目标窗口焦点。

在 VS Code 中，如果输入句点会触发覆盖测试行的补全窗口，可把测试文件的语言模式改为「纯文本」，或把 `editor.suggestOnTriggerCharacters` 设为 `false`。校准时保持光标在行末。

如果画面上其他应用频繁更新，可以手动限制校准的搜索范围。选区参数为采集帧像素坐标 `x,y,width,height`，`probe` 可以查看帧尺寸并可选输出用于定位的 PNG。

```bash
target/release/typometer probe --snapshot display.png
target/release/typometer run --roi 120,200,800,40 --count 100 --output editor.csv
```

结果保存为 CSV 和同名 JSON。当任意一方重名时，自动寻找可用的编号，例如 `editor-1.csv` 和 `editor-1.json`。预热样本默认有三个，单独标记。统计使用有效的正式样本，失败率按已尝试的正式样本计算。超时、授权撤销或采集异常会保留已记录的样本。超时信息区分按键后没有新帧和收到新帧但未确认句点，后者会报告已检查及未匹配的帧数。

## 上游截图回归

使用 [pavelfatin/typometer](https://github.com/pavelfatin/typometer/tree/2084acfec845fdb3042f0155adffd88f14117c00/src/test/resources/metrics) 提供的指标截图。已验证的上游提交为 `2084acfec845fdb3042f0155adffd88f14117c00`。在本项目目录运行：

```bash
TYPOMETER_UPSTREAM=/path/to/upstream/typometer \
  cargo test --release --locked upstream_editor_screenshots -- --ignored --nocapture
```

测试会读取每组的原始图、五句点图和长序列图，核对五点校准与后续 70 点识别，并用上游像素重建中间图，测试逐键核对。发布包中的测试代码使用本地上游仓库，截图仍存放在上游。

## 开发检查

安装 Rust stable 工具链和 `rustfmt` 后，可运行格式检查及平台构建检查：

```bash
cargo fmt --all -- --check
cargo check --locked
cargo check --locked --features gui
```

Linux GUI 构建还需要上文列出的 Fontconfig 和 xkbcommon 开发库。GitHub Actions 会在 Linux 和 Windows 上检查 CLI 与 GUI 功能的编译，并检查 Rust 格式。
