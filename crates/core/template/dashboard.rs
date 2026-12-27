#![no_std]
#![no_main]

// 嵌入式 60 FPS UI 避坑检查清单（见仓库 `docs/runtime-60fps.md`）：
// - 禁止在按键/通信回调里同步擦写 Flash（改用 `ravomio_hal::runtime::DeferredPersist`）
// - 禁止忙等背光/PWM 渐变完成（改用 `ravomio_hal::runtime::PwmFadeState`）
// - 禁止固定长延时与动画混频或同步阻塞转场（改用 `ravomio_hal::runtime::FramePacer`）

#[cfg(feature = "catcat")]
mod catcat;
mod model;
#[cfg(feature = "catcat")]
mod view;
#[cfg(not(feature = "catcat"))]
use model::Counter;
#[cfg(not(feature = "catcat"))]
use ravomio_hal::runtime::{DeferredPersist, FramePacer};

esp_bootloader_esp_idf::esp_app_desc!();

#[cfg(feature = "catcat")]
#[esp_hal::main]
fn main() -> ! {
    catcat::run(esp_hal::init(esp_hal::Config::default()))
}

#[cfg(not(feature = "catcat"))]
#[esp_hal::main]
fn main() -> ! {
    let _peripherals = esp_hal::init(esp_hal::Config::default());
    let delay = esp_hal::delay::Delay::new();
    let mut counter = Counter::default();
    let mut tick = esp_hal::time::Instant::now();
    let mut persist = DeferredPersist::new(1_500_000);
    let pacer = FramePacer::new(1_000, 16_000);

    loop {
        let now_us = esp_hal::time::Instant::now()
            .duration_since_epoch()
            .as_micros();
        let mut active = false;
        if tick.elapsed().as_millis() >= 1000 {
            esp_println::println!("Progress: {} / {}", counter.value(), Counter::MAX);
            counter.advance();
            persist.mark_dirty(now_us);
            tick = esp_hal::time::Instant::now();
            active = true;
        }
        if persist.should_flush(now_us, active, false) {
            // Persist state to Flash/NVS here once idle for 1.5 s.
            persist.mark_clean();
        }
        let wait_us = pacer.next_wait_ticks(active, persist.remaining_ticks(now_us));
        if wait_us > 0 {
            delay.delay_micros(wait_us.min(u32::MAX as u64) as u32);
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
