# Qt for MCUs 与 RavomIO（Mio）可比性说明与对照方案

> 关联 Issue：RavomIO/RavomIO#64（扩展 #11 的对照范围）
>
> 本文档仅定义可比性口径、支持矩阵与对照方案。**不包含任何未实测数据**；所有缺乏同板硬件或商业授权的条目均明确标注为「未测（仅架构比较）」。

## 1. 口径边界：Qt Quick 桌面 GPU 路径 vs Qt Quick Ultralite

开展横向对比前，必须先区分两种架构路径，禁止混用不同硬件或不同渲染后端的帧率结果：

| 维度 | Qt Quick（桌面 GPU 路径） | Qt Quick Ultralite（Qt for MCUs） |
| :--- | :--- | :--- |
| 运行目标 | 桌面 / 高性能嵌入式 Linux（OpenGL / Vulkan / Metal / D3D） | 裸机 / RTOS MCU（如 Cortex-M、RISC-V、特定 MCU 2D 加速核） |
| 场景图与运行时 | 动态场景图、完整 JS/QML 引擎、OS 线程模型 | 编译期静态 QML-to-C++ 代码生成、轻量运行时、无动态 JS 引擎 |
| 内存与缓冲 | 依赖 OS 虚拟内存与 GPU 显存，通常为 MB 级 | 静态分配为主，支持部分/双/行缓冲（依赖板级驱动） |
| 与 RavomIO 的可比性 | **不可直接比较**（硬件、OS、GPU 管线完全不同） | **架构可比**（均面向受限 MCU `no_std`/裸机或 RTOS 2D UI） |

## 2. 准入前提（先核对，再测量）

在记录任何帧率、耗时或内存数据前，必须逐项核对并记录以下条件：

1. **授权核对**：确认 Qt for MCUs 是否具备目标板型的有效商业或评估授权；无授权时不得虚构或引用他处数据，统一标为「未测」。
2. **板型与芯片一致**：所有参与对比的框架必须在**同一块物理开发板、同一主频、同一显示控制器与总线频率**下测量。禁止将桌面 GPU、模拟器或不同 MCU 的帧率放在同一张性能排名表中。
3. **后端一致**：明确记录渲染后端（纯软件 CPU 光栅化 vs PXP/DMA2D/GPU 2D 硬件加速）、像素格式（如 RGB565 / ARGB8888 / 1bpp 单色）、DMA 与传输模式（同步 SPI vs 异步 DMA）。
4. **主机模拟与板端测量分离**：主机模拟器（如 `mio sim`）与实板测量结果必须分表/分节标注，不得互相替代。

## 3. 框架对比与支持矩阵（架构层）

| 框架 | 参考版本 / 状态 | 渲染格式与管线 | 缓冲预算模型 | 授权 / 获取状态 | 同板实测状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Qt for MCUs (Qt Quick Ultralite)** | 未固定（视可用授权版本而定） | 静态编译 QML-to-C++；依赖目标板后端（软件或 2D 硬件加速，如 PXP/DMA2D），支持 RGB565/ARGB 等 | 静态/按层/行缓冲或全帧缓冲（依赖板级实现） | 商业授权（评估版受限） | **未测**（缺同板授权，仅架构比较） |
| **LVGL** | 未固定（需在实测时锁定 release tag） | C 运行时控件树；软件渲染或板级加速，常用 RGB565 / 1bpp / ARGB8888 | 单/双部分行缓冲（draw buffer）或全帧缓冲 | MIT | **未测**（待同板对照时锁定版本与配置） |
| **Slint** | 未固定（需在实测时锁定 release tag） | 声明式 `.slint` 编译期生成 Rust/C++；`no_std` 软件渲染器支持 RGB565 | 行缓冲 / 局部刷新缓冲 | GPLv3 / 商业 / 特定开源许可 | **未测**（待同板对照时锁定版本与配置） |
| **Mio (RavomIO)** | 本仓库当前 `main`（Rust 2024，MSRV `1.89`） | `crates/ui`（`ravomio-ui`）`no_std` 2D UI、布局、组件与 damage/surface 原语；ST7789 等驱动位于 `crates/hal` | 按 surface / damage 区域与驱动配置控制，板级能力按需开启 | 见仓库根目录许可 | **未测**（当前无同板多框架实测数据） |

## 4. 最小可复现样例（主机模拟）

保持既有工程默认行为，不修改默认模板或板级配置。以下命令仅在**主机模拟**环境验证 RavomIO（Mio）自身行为，**不代表 MCU 实板帧率或功耗**。

### 4.1 仓库工作区单测验证

```sh
cargo test -p ravomio-ui --locked
```

**预期结果**：`ravomio-ui` 单元测试与文档测试全部通过（退出码 `0`）。

### 4.2 最小 UI 工程模拟运行

```sh
cargo build --locked
MIO="$PWD/target/debug/mio"
WORKDIR="$(mktemp -d)"
cd "$WORKDIR"
"$MIO" new dashboard --ui
cd dashboard
cargo test --manifest-path preview/Cargo.toml --target "$(rustc --print host-tuple)"
"$MIO" sim --speed 2
```

**预期结果**：
- `preview` 主机侧测试通过。
- `mio sim --speed 2` 启动虚拟显示器；按 2x 倍速推进计数器状态，支持 Pause/Resume、Step +1s、Reset clock（详见 [`bench/README.md`](README.md)）。
- 说明：该模拟反映的是计数器状态，不是 MCU 指令周期或 ST7789 物理像素吞吐。

## 5. 未来同板对照记录模板（待有授权与实板时填写）

一旦具备同一块开发板与合法授权，按以下字段分别记录（主机模拟与板端测量分开填写），并附相同输入的前后对照：

- **环境元数据**：开发板型号、MCU 主频、RAM/Flash 配置、显示控制器与分辨率、总线类型与频率、工具链版本。
- **输入与场景**：固定相同的分辨率、色深、页面元素数量与动画/刷新输入。
- **测量指标（仅填实测值，未测填 `N/A`）**：
  - 静态 Flash 占用（bytes）
  - 静态 RAM / 缓冲预算（bytes）
  - 单帧渲染耗时（软件 vs 加速分开）
  - 端到端刷屏延迟 / 稳定帧率
  - 备注（授权状态、构建标志、是否开启板级可选能力）
