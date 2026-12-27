# 嵌入式 60 FPS UI 运行时模式与防卡顿指南

在真实 MCU（如 ESP32-C3、STM32、RP2040）上实现稳定 60 FPS（单帧预算 `16.6 ms`）时，决定体感流畅度的往往不仅是图形引擎的像素渲染耗时，更关键的是 **外设操作与主循环调度是否会阻塞 CPU 或关中断**。

本文档沉淀了从 CATCAT 实机调优提炼的三套 `#![no_std]`、零堆分配、芯片无关运行时原语（位于 [`crates/hal/src/runtime.rs`](../crates/hal/src/runtime.rs)），以及对应的官方脚手架模板与避坑检查清单。所有原语均以通用 `u64` 单调时钟刻度（如微秒 `µs` 或毫秒 `ms`）驱动，同时兼容 `embassy` 异步任务循环与裸机轮询循环。

---

## 1. CATCAT ESP32-C3 实机优化前后延迟对比

以下数据来自 CATCAT 实机（ESP32-C3 @ 160 MHz + ST7789 284×240 SPI GDMA + BLE + USB CLI）在开启相同 UI 渲染管线下的交互响应实测对比（Issue #23）：

| 交互场景 | 阻塞根因（优化前） | 优化前实测延迟 | 运行时改造方案（优化后） | 优化后实测延迟 |
| :--- | :--- | :--- | :--- | :--- |
| 切色 / 调亮度 / 修改设置 | 交互回调内直接调用 `save_settings()` 同步擦写 4 KB Flash 扇区，触发 ESP32-C3 关中断并暂停 XIP | **30–80 ms**（直接吞掉动画前 2–5 帧，且加速 Flash 磨损） | [`DeferredPersist`](../crates/hal/src/runtime.rs)：回调仅置脏标记，等待「无动画 + 无按键按住 + 空闲 ≥ 1.5 s」或休眠前统一落盘 | **4.5–16 ms** |
| 调亮度 / 唤醒 / 休眠背光渐变 | `BacklightPwm::fade_to()` 内 `while is_duty_fade_running() {}` 忙等硬件 LEDC 渐变结束 | **80–200 ms**（渐变期间整个 UI 与按键动画冻结） | [`PwmFadeState`](../crates/hal/src/runtime.rs)：启动非阻塞硬件 LEDC 渐变，中途再次调亮度时基于整数线性插值无跳变改向 | **5.5–6.7 ms** |
| 动画帧与空闲待机调度 | 固定长延时（如 12–20 ms）与动画混频，或无休眠死循环饿死通信栈 | 动画抖动或 BLE/USB 饥饿 | [`FramePacer`](../crates/hal/src/runtime.rs)：活跃态 1 ms 细粒度让出（帧抖动 `< 1 ms`、不饿死 BLE/USB），静止态 16–50 ms 长休眠且 0 SPI 流量 | 帧抖动 `< 1 ms`；静止态 0 SPI 流量 |

---

## 2. 三大 `#![no_std]` 运行时原语

### 2.1 `DeferredPersist`：Flash / NVS 去抖延迟落盘

**适用场景**：亮度、选色、旋转方向、设备偏好等用户高频调整但需要掉电保存的状态。

**核心机制**：
- 交互回调里只做内存更新并调用 `persist.mark_dirty(now_us)`（`O(1)`，不访问 Flash），连续多次操作会自动重置去抖计时器。
- 主循环仅在 `persist.should_flush(now_us, animating, input_active)` 返回 `true` 时才执行真正的 Flash 扇区擦写，并随后调用 `persist.mark_clean()`。
- 满足以下全部条件才会落盘：`dirty == true`、`!animating`、`!input_active` 且 `now.saturating_sub(dirty_since) >= idle_delay_ticks`（推荐 `1_500_000 µs` = `1.5 s`）。
- 进入休眠前调用 `persist.should_flush_before_sleep()`，无视去抖倒计时强制落盘一次，防止休眠掉电丢数据。

```rust
use ravomio_hal::runtime::DeferredPersist;

let mut persist = DeferredPersist::new(1_500_000); // 1.5 s (microsecond ticks)

// 1) 按键 / BLE / USB 回调：绝不直接写 Flash
settings.brightness = next;
persist.mark_dirty(now_us);

// 2) 进入低功耗休眠前：强制兜底落盘
if entering_sleep && persist.should_flush_before_sleep() {
    store.save_settings(&settings);
    persist.mark_clean();
}

// 3) 主循环尾部：无动画、无按键按住且满 1.5 s 空闲后统一写 Flash
if persist.should_flush(now_us, animating, input_active) {
    store.save_settings(&settings);
    persist.mark_clean();
}
```

### 2.2 `PwmFadeState`：非阻塞硬件 PWM / 背光渐变与中途改向

**适用场景**：屏幕背光淡入/淡出/调亮度、状态灯呼吸、蜂鸣器或马达包络等外设 PWM 渐变。

**核心机制**：
- 绝不使用 `while channel.is_duty_fade_running() {}` 阻塞主循环。
- 每次需要改变目标亮度时调用 `fade.retarget(now_us, target_duty, duration_us)`：
  - 若上一段渐变仍在进行中，自动通过 **纯整数线性插值（零 `f32`、零溢出）** 快照当前实时占空比 `from_duty`，从当前位置无缝改向到新目标，彻底避免背光闪烁或跳变。
  - 返回 `PwmFadeCommand { from_duty, to_duty, duration_ticks }`：
    - 若 `cmd.is_instant()` 为 `true`（`duration_ticks == 0` 或目标等于当前值），直接调用硬件 `set_duty`；
    - 否则调用硬件非阻塞渐变（如 ESP32 LEDC `start_duty_fade`），若硬件不支持或返回错误再回退到 `set_duty` 或在主循环用 `fade.sample(now_us)` 软件步进。
- 对于低电平点亮（Active-LOW，如 CATCAT `GPIO8`）的背光通道，使用 `PwmFadeState::invert_duty(duty, max_duty)` 转换为硬件占空比。

```rust
use ravomio_hal::runtime::PwmFadeState;

let mut backlight = PwmFadeState::new(0); // 逻辑亮度 0..=100

let cmd = backlight.retarget(now_us, 85, 120_000); // 120 ms 淡入至 85%
let hw_to = PwmFadeState::invert_duty(cmd.to_duty, 100) as u8;
if cmd.is_instant() {
    let _ = ledc_channel.set_duty(hw_to);
} else {
    let hw_from = PwmFadeState::invert_duty(cmd.from_duty, 100) as u8;
    let duration_ms = (cmd.duration_ticks / 1_000).min(u16::MAX as u64) as u16;
    if ledc_channel.start_duty_fade(hw_from, hw_to, duration_ms).is_err() {
        let _ = ledc_channel.set_duty(hw_to);
    }
}
```

### 2.3 `FramePacer`：活跃 / 空闲双档主循环调度

**适用场景**：同时运行 60 FPS UI 动画与 BLE/Wi-Fi/USB 通信栈的 `embassy` 异步或裸机轮询主循环。

**核心机制**：
- **活跃态（`FrameMode::Active`）**：当本帧有渲染输出、页面转场、按键回弹或软件 PWM 渐变活跃时，返回短让出时间 `active_yield_ticks`（推荐 `1_000 µs` = `1 ms`），确保 BLE/USB/定时器中断不饿死且帧时间抖动 `< 1 ms`。
- **空闲态（`FrameMode::Idle`）**：所有动画与渲染静止后进入长休眠 `idle_sleep_ticks`（如 `16_000`–`50_000 µs`），期间 **0 SPI 流量**。
- 当传入 `persist.remaining_ticks(now_us)` 时，`next_wait_ticks` 在空闲态会自动取 `idle_sleep_ticks.min(remaining)`，确保去抖落盘准时触发而不会睡过头。
- 通过 `pacer.can_deep_sleep(animating, input_active, persist.remaining_ticks(now_us))` 判断是否满足深度休眠交接条件（无动画、无输入、无待写脏数据）。

#### `embassy` 异步主循环示例

```rust
use embassy_time::Timer;
use ravomio_hal::runtime::{DeferredPersist, FramePacer, PwmFadeState};

let mut persist = DeferredPersist::new(1_500_000);
let mut backlight = PwmFadeState::new(0);
let pacer = FramePacer::new(1_000, 16_000);

loop {
    // 1. 非阻塞轮询按键 / USB / BLE（回调中只改内存与 persist.mark_dirty(now_us)）
    // 2. 执行增量渲染与非阻塞动画步进
    let rendered = draw_dirty_frame(now_us);
    let _ = backlight.sample(now_us);

    let animating = rendered || ui_animating() || backlight.is_active(now_us);
    if persist.should_flush(now_us, animating, input_active) {
        store.save_settings(&settings);
        persist.mark_clean();
    }

    let wait_us = pacer.next_wait_ticks(animating, persist.remaining_ticks(now_us));
    if wait_us > 0 {
        Timer::after_micros(wait_us).await;
    }
}
```

#### 裸机轮询主循环示例

见 `mio new <name> --ui` 自动生成的 `src/catcat.rs` 与 `src/main.rs`：直接将 `Timer::after_micros(wait_us).await` 替换为 `delay.delay_micros(wait_us as u32)`（或在满足 `pacer.can_deep_sleep(...)` 时进入 WFI / 轻休眠等待 GPIO 中断唤醒）。

---

## 3. 嵌入式 60 FPS UI 避坑检查清单

在合入任何固件改动或评审嵌入式 UI 工程前，逐项核对以下清单：

- [ ] **禁止在交互回调中同步擦写 Flash / NVS**：按键、旋钮、USB CLI、BLE GATT 回调内只更新 RAM 状态并调用 `DeferredPersist::mark_dirty(now)`；禁止直接调用 `save_settings()` / `erase_sector()`。
- [ ] **休眠前必须检查兜底落盘**：熄屏或进入低功耗前调用 `DeferredPersist::should_flush_before_sleep()`，避免最后 1.5 s 内的设置丢失。
- [ ] **禁止忙等硬件 PWM / 背光渐变**：严禁出现 `while is_duty_fade_running() {}` 或在主循环里用 `for` + `delay_ms()` 阻塞做亮度渐变；必须使用 `PwmFadeState::retarget` 驱动非阻塞硬件渐变或每帧非阻塞采样。
- [ ] **禁止同步阻塞式页面转场**：页面切换必须通过时间驱动的增量转场原语（如 `DirectionalWipe` / `CircularTransition` / `RasterFade`）逐帧推进，禁止在 `switch_page()` 内用阻塞循环刷完整段过渡动画。
- [ ] **禁止用单一固定长延时同时跑动画和空闲待机**：必须通过 `FramePacer` 区分活跃态（`~1 ms` 细粒度让出）与静止态（`16–50 ms` 长休眠且 0 SPI 刷屏），避免通信栈饥饿或动画掉帧。
- [ ] **活跃通信与渲染解耦**：BLE / USB 收包只入队轻量事件，在主循环统一消费；OTA 或大块图案写 Flash 前先暂停动画并提示同步状态。
