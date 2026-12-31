# RavomIO

面向嵌入式 Rust 的跨平台 CLI 与工具链，负责工程脚手架、桌面预览/模拟、构建诊断、烧录监控与上板验证；当前以 ESP32-C3（含 ST7789 / CATCAT）与 STM32C532（OLED）为主要验证板卡，长期目标覆盖更广泛的 MCU 与 Linux 终端。与独立图形引擎 [Mio](https://github.com/RavomIO/Mio) 的分工及远期协同方向见 [PRD.md](PRD.md)。官网：https://ravomio.github.io/ （独立仓库）。

## 近期合入的能力亮点

- **CLI 与工程管理**（`crates/cli`、`crates/core`）：支持 `mio explain` 重建原因诊断、向上自动定位工程根目录（`--project`）、`flash`/`clean` 的 `--dry-run` 预览、多板显式端口校验、`Ctrl-C` 子进程组清理、串口日志轮转/模块过滤/断线重连，以及版本化 JSON Schema（`schemas/cli/v1/`）。
- **构建与配置安全**（`crates/core`）：分区大小与重叠预检、`mio.toml` 源码定位诊断与版本迁移预览/备份/回滚、三方模板升级冲突检测、并发构建目录隔离、链接映射表（`link_map`）解析与 RAM 预算分析。
- **HAL 与面板驱动原语**（`crates/hal`）：ISR 到 UI 有界事件队列、协作式条带让步与看门狗进度监控、非阻塞 EPD 刷新与温度区策略、窗口对齐、DMA 弹性缓冲 / D-cache 维护特征、RGB VBLANK 交换与 SPI 波特率恢复。
- **宿主仿真与可观测性**（`crates/host`、`crates/ui`）：Perfetto Trace Event JSON 导出、帧耗时调试器与冷启动/唤醒分段计时、像素拾取与布局检查器、无障碍语义树 diff、输入轨迹缩减器、黄金截图审批流程与帧率质量滞回降级控制器。

## 本地试用

在仓库根目录执行。使用绝对路径，不覆盖 PATH 中已有的 `mio`。

```sh
cargo build --locked
MIO="$PWD/target/debug/mio"
"$MIO" doctor
"$MIO" doctor --json   # CI / 脚本可读的带版本号 JSON 自检报告
```

需要 Rust stable、Cargo、rustup、ESP32-C3 目标和 espflash。根据检查结果补齐缺少的工具：

```sh
rustup target add riscv32imc-unknown-none-elf
cargo install espflash --locked
```

在仓库外创建一个新工程（交互终端下省略目录名可启动引导式向导；完整参数模式或 CI 管道不会阻塞等待输入）：

```sh
cd "$(mktemp -d)"
"$MIO" new                              # 交互终端：逐步选择目录、串口/图形模板并确认
"$MIO" new hello --board esp32-c3-devkitm-1  # 参数模式：直接生成，无额外提问
cd hello
"$MIO" b --release
"$MIO" b --release --json               # 输出含 status / artifact / stage 的 JSON 结果
```

确认连接正确的 ESP32-C3 后，执行 `"$MIO" r --release -p /dev/ttyACM0` 编译、写入设备并监视串口。请按实际端口替换路径。预期每秒输出 `Hello from RavomIO!`。`f` 仅构建并烧录，`m -b 115200` 仅监视，`c` 调用 cargo clean。`init` 只接受空目录。

`mio.toml` 声明 `board` 和 `monitor_baud`。固件是标准 Cargo 工程，依赖由 Cargo 管理。目前仅支持单个固件二进制。

## 一份界面，两个后端

```sh
cd "$(mktemp -d)"
"$MIO" new dashboard --ui
cd dashboard
"$MIO" preview          # 桌面窗口手动交互
"$MIO" sim --speed 2    # 虚拟时钟，可暂停、单步和重置
"$MIO" b --release --catcat  # 仅编译 CATCAT 屏端固件
```

`src/model.rs` 保存状态，`src/view.rs` 为桌面和 CATCAT 共用的 284×240 界面，按 4 行一批渲染 RGB565。生成的 `runtime/crates/` 包含 `ravomio-ui`（`no_std` 绘制和控件）、`ravomio-hal`（硬件接口与 `runtime` 防卡顿调度原语）和 `ravomio-host`（桌面窗口与 Linux framebuffer）。桌面预览由 `preview/` 接入窗口，固件不依赖窗口系统。`Reset` 重置应用，`Reset clock` 同时重置并暂停模拟时钟。关于 Flash 去抖延迟落盘、非阻塞背光渐变与活跃/空闲双档调度，见 [docs/runtime-60fps.md](docs/runtime-60fps.md)。

普通构建只输出串口。仅在确认 CATCAT 接线后使用 `mio run --release --catcat`（会覆盖设备）。ST7789 284×240，SPI Mode 3，GPIO7/6/4 为 SCK/MOSI/DC，GPIO8 低电平点亮背光，GPIO1/5 对应 Advance/Reset。驱动已经交叉链接，实际显示和按钮仍待实板验证。这是共享 UI 示例，不是 CATCAT 完整应用移植。

## 独立示例

在仓库根目录执行：

```sh
cargo run -p ravomio-host --example simulator
cargo run -p ravomio-host --example designer
bash crates/host/scripts/hot_reload.sh  # Linux，监听源码和 live_ui.cfg
rustup target add thumbv8m.main-none-eabi
(cd boards/stm32c532-oled && cargo build --release --locked)  # 只构建，不烧录
```

`boards/` 中的独立固件使用各自的 `.cargo/config.toml`，不是 `mio new` 可选的板卡。UI 移植来源和字体许可见 `crates/ui/NOTICE`、`LICENSE` 和 `font-licenses/`。

## 开发验证

`cargo test --workspace --locked` 覆盖生成工程清单、防覆盖、板卡校验、构建失败不调烧录器、伪终端交互向导（`Esc` 返回、`Ctrl+C` 取消、40 列窄屏、`NO_COLOR`、`TERM=dumb`）以及 `doctor --json` / `build --json` 机器输出。`cargo clippy --workspace --all-targets --locked -- -D warnings` 检查主机代码。两者均不替代目标固件构建或实板验证。
