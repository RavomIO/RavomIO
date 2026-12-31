//! Host-simulated multi-display example demonstrating independent refresh cadences
//! and fault isolation between a primary RGB565 TFT (`St7789`) and a secondary
//! 1-bit paged OLED (`Ssd1306I2c`).
//!
//! Run with:
//!   cargo run -p ravomio-hal --example multi_display
//!
//! Note: All byte counts and RAM figures reported here are host-side simulation
//! measurements (mock SPI/I2C buses, not physical board measurements).

use core::convert::Infallible;
use core::fmt;
use std::cell::RefCell;
use std::rc::Rc;

use embedded_hal::delay::DelayNs;
use embedded_hal::digital::{ErrorType as PinErrorType, OutputPin};
use embedded_hal::i2c::{
    Error as I2cError, ErrorKind as I2cErrorKind, ErrorType as I2cErrorType, I2c,
    Operation as I2cOperation, SevenBitAddress,
};
use embedded_hal::spi::{
    Error as SpiError, ErrorKind as SpiErrorKind, ErrorType as SpiErrorType, Operation as SpiOp,
    SpiDevice,
};

use ravomio_hal::{NoPin, OledConfig, Ssd1306I2c, St7789, St7789Config};
use ravomio_ui::{Color, DisplaySink, IRect, MonoPageSink, Pixel, Rgb565};

const COLOR_W: u16 = 240;
const COLOR_H: u16 = 240;
const COLOR_STRIP_H: u16 = 16;
const COLOR_STRIP_RAM: usize = COLOR_W as usize * COLOR_STRIP_H as usize * 2;

const MONO_W: u16 = 128;
const MONO_H: u16 = 64;
const MONO_PAGES: usize = (MONO_H / 8) as usize;
const MONO_RAM: usize = MONO_W as usize * MONO_PAGES;

/// Shared application model driving both displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AppModel {
    tick: u32,
    value: u16,
    alert: bool,
}

/// Per-display refresh and fault-isolation state.
#[derive(Debug, Clone, Copy, Default)]
struct DisplayState {
    dirty: bool,
    needs_full_sync: bool,
    committed_frames: u32,
    failed_flushes: u32,
    full_syncs: u32,
    bytes_sent: usize,
    ram_bytes: usize,
    last_committed_tick: Option<u32>,
}

impl DisplayState {
    fn new(ram_bytes: usize) -> Self {
        Self {
            dirty: true,
            needs_full_sync: true,
            ram_bytes,
            ..Self::default()
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn record_failure(&mut self) {
        self.failed_flushes += 1;
        // Preserve dirty work and force a full frame once the bus recovers.
        self.dirty = true;
        self.needs_full_sync = true;
    }

    fn record_success(&mut self, tick: u32, bytes: usize, was_full_sync: bool) {
        self.dirty = false;
        self.needs_full_sync = false;
        self.committed_frames += 1;
        self.bytes_sent += bytes;
        self.last_committed_tick = Some(tick);
        if was_full_sync {
            self.full_syncs += 1;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MockBusError {
    Disconnected,
}

impl fmt::Display for MockBusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => f.write_str("simulated bus disconnected"),
        }
    }
}

impl SpiError for MockBusError {
    fn kind(&self) -> SpiErrorKind {
        SpiErrorKind::Other
    }
}

impl I2cError for MockBusError {
    fn kind(&self) -> I2cErrorKind {
        I2cErrorKind::Other
    }
}

struct NoopDelay;
impl DelayNs for NoopDelay {
    fn delay_ns(&mut self, _: u32) {}
}

struct NoopDc;
impl PinErrorType for NoopDc {
    type Error = Infallible;
}
impl OutputPin for NoopDc {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Default)]
struct BusState {
    connected: bool,
    bytes: usize,
}

impl BusState {
    fn connected() -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            connected: true,
            bytes: 0,
        }))
    }
}

struct MockSpiBus(Rc<RefCell<BusState>>);

impl SpiErrorType for MockSpiBus {
    type Error = MockBusError;
}

impl SpiDevice for MockSpiBus {
    fn transaction(&mut self, operations: &mut [SpiOp<'_, u8>]) -> Result<(), Self::Error> {
        let mut st = self.0.borrow_mut();
        if !st.connected {
            return Err(MockBusError::Disconnected);
        }
        for op in operations {
            match op {
                SpiOp::Write(buf) => st.bytes += buf.len(),
                SpiOp::Transfer(_, buf) => st.bytes += buf.len(),
                SpiOp::TransferInPlace(buf) => st.bytes += buf.len(),
                SpiOp::Read(buf) => st.bytes += buf.len(),
                SpiOp::DelayNs(_) => {}
            }
        }
        Ok(())
    }
}

struct MockI2cBus(Rc<RefCell<BusState>>);

impl I2cErrorType for MockI2cBus {
    type Error = MockBusError;
}

impl I2c for MockI2cBus {
    fn transaction(
        &mut self,
        _address: SevenBitAddress,
        operations: &mut [I2cOperation<'_>],
    ) -> Result<(), Self::Error> {
        let mut st = self.0.borrow_mut();
        if !st.connected {
            return Err(MockBusError::Disconnected);
        }
        for op in operations {
            match op {
                I2cOperation::Write(buf) => st.bytes += buf.len(),
                I2cOperation::Read(buf) => st.bytes += buf.len(),
            }
        }
        Ok(())
    }
}

fn render_color_frame(
    driver: &mut St7789<MockSpiBus, NoopDc, NoPin>,
    bus: &Rc<RefCell<BusState>>,
    state: &mut DisplayState,
    model: AppModel,
    strip: &mut [Rgb565],
) {
    let before = bus.borrow().bytes;
    let color = if model.alert {
        Rgb565::from_color(Color::rgb(220, 40, 40))
    } else {
        Rgb565::from_color(Color::rgb(20, 120, 220))
    };
    strip.fill(color);

    let full = state.needs_full_sync;
    let result = if full {
        let mut ok = Ok(());
        let mut y = 0u16;
        while y < COLOR_H {
            let h = COLOR_STRIP_H.min(COLOR_H - y);
            let sub = IRect::new(0, y as i32, COLOR_W as i32, h as i32);
            let len = COLOR_W as usize * h as usize;
            if let Err(e) = driver.flush(sub, &strip[..len]) {
                ok = Err(e);
                break;
            }
            y += h;
        }
        ok
    } else {
        driver.flush(IRect::new(0, 0, COLOR_W as i32, COLOR_STRIP_H as i32), strip)
    };

    match result {
        Ok(()) => {
            let sent = bus.borrow().bytes - before;
            state.record_success(model.tick, sent, full);
        }
        Err(_) => state.record_failure(),
    }
}

fn render_mono_frame(
    driver: &mut Ssd1306I2c<MockI2cBus>,
    bus: &Rc<RefCell<BusState>>,
    state: &mut DisplayState,
    model: AppModel,
    pages: &mut [u8],
) {
    let before = bus.borrow().bytes;
    let pattern = (model.value & 0xFF) as u8;
    let full = state.needs_full_sync;

    let result = if full {
        pages.fill(pattern);
        let mut ok = Ok(());
        for page in 0..MONO_PAGES as u8 {
            let start = page as usize * MONO_W as usize;
            let end = start + MONO_W as usize;
            if let Err(e) = driver.flush_page(page, 0, &pages[start..end]) {
                ok = Err(e);
                break;
            }
        }
        ok
    } else {
        pages[..MONO_W as usize].fill(pattern);
        driver.flush_page(0, 0, &pages[..MONO_W as usize])
    };

    match result {
        Ok(()) => {
            let sent = bus.borrow().bytes - before;
            state.record_success(model.tick, sent, full);
        }
        Err(_) => state.record_failure(),
    }
}

fn main() {
    let color_bus = BusState::connected();
    let mut color_driver = St7789::new(
        MockSpiBus(Rc::clone(&color_bus)),
        NoopDc,
        NoPin,
        St7789Config::square_240x240(),
    );
    color_driver.init(&mut NoopDelay).expect("color init");

    let mono_bus = BusState::connected();
    let mut mono_driver = Ssd1306I2c::new(
        MockI2cBus(Rc::clone(&mono_bus)),
        OledConfig::ssd1306_128x64(),
    );
    mono_driver.init().expect("mono init");

    let mut color_state = DisplayState::new(COLOR_STRIP_RAM);
    let mut mono_state = DisplayState::new(MONO_RAM);
    let mut color_strip = vec![Rgb565::BLACK; COLOR_W as usize * COLOR_STRIP_H as usize];
    let mut mono_pages = vec![0u8; MONO_RAM];

    for tick in 0..8u32 {
        let model = AppModel {
            tick,
            value: (tick as u16) * 10,
            alert: tick == 3,
        };

        // Inject disconnect on the secondary OLED for ticks 2..=4, then recover.
        mono_bus.borrow_mut().connected = !(2..=4).contains(&tick);

        // Shared model changed: mark both displays dirty independently.
        color_state.mark_dirty();
        mono_state.mark_dirty();

        // Primary color display refreshes every tick.
        if color_state.dirty {
            render_color_frame(
                &mut color_driver,
                &color_bus,
                &mut color_state,
                model,
                &mut color_strip,
            );
        }

        // Secondary mono OLED refreshes every 2 ticks, or immediately when recovering.
        if mono_state.dirty && (tick % 2 == 0 || mono_state.needs_full_sync) {
            render_mono_frame(
                &mut mono_driver,
                &mono_bus,
                &mut mono_state,
                model,
                &mut mono_pages,
            );
        }

        println!(
            "tick={tick} color(ok={}, fail={}, last={:?}) mono(conn={}, ok={}, fail={}, full={}, last={:?})",
            color_state.committed_frames,
            color_state.failed_flushes,
            color_state.last_committed_tick,
            mono_bus.borrow().connected,
            mono_state.committed_frames,
            mono_state.failed_flushes,
            mono_state.full_syncs,
            mono_state.last_committed_tick,
        );
    }

    println!("\n=== Host Simulation Summary (not board measurement) ===");
    println!(
        "color ST7789 : committed={} failed={} full_syncs={} bytes={} ram={}B",
        color_state.committed_frames,
        color_state.failed_flushes,
        color_state.full_syncs,
        color_state.bytes_sent,
        color_state.ram_bytes,
    );
    println!(
        "mono  SSD1306: committed={} failed={} full_syncs={} bytes={} ram={}B",
        mono_state.committed_frames,
        mono_state.failed_flushes,
        mono_state.full_syncs,
        mono_state.bytes_sent,
        mono_state.ram_bytes,
    );
}
