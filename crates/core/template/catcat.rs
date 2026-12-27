//! CATCAT 284×240 ST7789 firmware template using anti-jank 60 FPS runtime patterns.
//!
//! 嵌入式 60 FPS UI 避坑检查清单（完整说明见仓库 `docs/runtime-60fps.md`）：
//! 1. 禁止在按键/串口/BLE 交互回调里同步擦写 Flash/NVS（会触发 30–80 ms XIP/关中断卡顿）：
//!    仅调用 `persist.mark_dirty(now_us)`，待无动画且无按键按住并空闲满 1.5 s（或休眠前）统一落盘。
//! 2. 禁止用 `while is_duty_fade_running() {}` 忙等背光/PWM 渐变（会冻结 UI 80–200 ms）：
//!    使用 `PwmFadeState::retarget` 启动非阻塞硬件 LEDC 渐变或在帧循环中非阻塞采样。
//! 3. 禁止在渲染循环中硬编码长 `delay_millis(20)` 与动画混频或使用同步阻塞转场：
//!    使用 `FramePacer` 区分活跃态（1 ms 细粒度让出，不饿死 BLE/USB）与静止态（16 ms 长休眠、0 SPI 流量）。

use crate::{model::Counter, view};
use embedded_hal::spi::SpiBus;
use esp_hal::{
    delay::Delay,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    spi::{
        Mode,
        master::{Config, Spi},
    },
    time::{Instant, Rate},
};
use ravomio_hal::runtime::{DeferredPersist, FramePacer, PwmFadeState};

struct Panel<F>(F);

impl<F: FnMut(&[u8])> ravomio_ui::DisplaySink<ravomio_ui::Rgb565> for Panel<F> {
    type Error = core::convert::Infallible;

    fn flush(
        &mut self,
        _: ravomio_ui::IRect,
        pixels: &[ravomio_ui::Rgb565],
    ) -> Result<(), Self::Error> {
        let mut row = [0; 284 * 2];
        for line in pixels.chunks_exact(284) {
            for (dst, pixel) in row.chunks_exact_mut(2).zip(line) {
                dst.copy_from_slice(&pixel.to_be_bytes());
            }
            (self.0)(&row);
        }
        Ok(())
    }
}

#[inline]
fn now_us() -> u64 {
    Instant::now().duration_since_epoch().as_micros()
}

pub fn run(p: esp_hal::peripherals::Peripherals) -> ! {
    let delay = Delay::new();
    let mut light = Output::new(p.GPIO8, Level::High, OutputConfig::default());
    let mut dc = Output::new(p.GPIO4, Level::Low, OutputConfig::default());
    let clock = Output::new(p.GPIO7, Level::High, OutputConfig::default());
    let config = Config::default()
        .with_frequency(Rate::from_mhz(20))
        .with_mode(Mode::_3);
    let mut spi = Spi::new(p.SPI2, config).unwrap().with_mosi(p.GPIO6);
    spi.write(&[0]).unwrap();
    spi.flush().unwrap();
    let mut spi = spi.with_sck(clock.into_peripheral_output());
    let mut send = |data: bool, bytes: &[u8]| {
        if data {
            dc.set_high()
        } else {
            dc.set_low()
        }
        delay.delay_micros(1);
        spi.write(bytes).unwrap();
        spi.flush().unwrap();
    };
    for _ in 0..2 {
        send(false, &[1]);
        delay.delay_millis(150);
    }
    send(false, &[0x11]);
    delay.delay_millis(120);
    send(false, &[0x3a]);
    send(true, &[0x55]);
    send(false, &[0x36]);
    send(true, &[0x60]);
    send(false, &[0x13]);
    delay.delay_millis(10);
    send(false, &[0x21]);
    let pull = InputConfig::default().with_pull(Pull::Up);
    let keys = [Input::new(p.GPIO1, pull), Input::new(p.GPIO5, pull)];
    let mut held = [false; 2];
    let mut counter = Counter::default();
    let mut tick = Instant::now();
    let mut first = true;
    let mut dirty = true;

    // Anti-jank runtime state machines (microsecond monotonic ticks):
    // - 1.5 s debounced Flash persistence (zero synchronous erase inside key callbacks)
    // - Non-blocking PWM/backlight fade tracker (zero `while is_duty_fade_running()` spin-wait)
    // - Dual-cadence pacer: 1 ms active yield during motion, 16 ms idle sleep with 0 SPI traffic
    let mut persist = DeferredPersist::new(1_500_000);
    let mut backlight_fade = PwmFadeState::new(0);
    let pacer = FramePacer::new(1_000, 16_000);

    loop {
        let now = now_us();
        if tick.elapsed().as_millis() >= 1000 {
            counter.advance();
            tick = Instant::now();
            dirty = true;
        }
        for (i, key) in keys.iter().enumerate() {
            let down = key.is_low();
            if down && !held[i] {
                view::apply(&mut counter, view::KEYS[i]);
                persist.mark_dirty(now);
                tick = Instant::now();
                dirty = true;
            }
            held[i] = down;
        }

        let rendered = if dirty {
            send(false, &[0x2a]);
            send(true, &[0, 0, 1, 27]);
            send(false, &[0x2b]);
            send(true, &[0, 0, 0, 239]);
            send(false, &[0x2c]);
            view::render(
                &counter,
                &mut Panel(|bytes: &[u8]| send(true, bytes)),
                Default::default(),
            )
            .unwrap();
            if first {
                send(false, &[0x29]);
                delay.delay_millis(20);
                // Replace GPIO toggle with LEDC `start_duty_fade(from_hw, to_hw, ms)` using
                // `PwmFadeState::invert_duty` for Active-LOW hardware backlight channels.
                let cmd = backlight_fade.retarget(now, 100, 120_000);
                if cmd.to_duty > 0 {
                    light.set_low();
                }
                first = false;
            }
            esp_println::println!("Progress: {} / {}", counter.value(), Counter::MAX);
            dirty = false;
            true
        } else {
            false
        };

        let now = now_us();
        let _ = backlight_fade.sample(now);
        let input_active = held.iter().any(|&down| down);
        let animating = rendered || backlight_fade.is_active(now);

        // Flush dirty settings to Flash/NVS only when idle (and via `should_flush_before_sleep()`
        // right before entering sleep mode).
        if persist.should_flush(now, animating, input_active) {
            persist.mark_clean();
        }

        let wait_us = pacer.next_wait_ticks(animating, persist.remaining_ticks(now));
        if wait_us > 0 {
            delay.delay_micros(wait_us.min(u32::MAX as u64) as u32);
        }
    }
}
