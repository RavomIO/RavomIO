//! Tests verifying independent refresh cadences and fault isolation between
//! two displays sharing a single application model.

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

#[derive(Debug, Clone, Copy)]
struct Disconnected;

impl fmt::Display for Disconnected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("disconnected")
    }
}
impl SpiError for Disconnected {
    fn kind(&self) -> SpiErrorKind {
        SpiErrorKind::Other
    }
}
impl I2cError for Disconnected {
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

struct MockSpi(Rc<RefCell<BusState>>);
impl SpiErrorType for MockSpi {
    type Error = Disconnected;
}
impl SpiDevice for MockSpi {
    fn transaction(&mut self, ops: &mut [SpiOp<'_, u8>]) -> Result<(), Self::Error> {
        let mut st = self.0.borrow_mut();
        if !st.connected {
            return Err(Disconnected);
        }
        for op in ops {
            if let SpiOp::Write(b) = op {
                st.bytes += b.len();
            }
        }
        Ok(())
    }
}

struct MockI2c(Rc<RefCell<BusState>>);
impl I2cErrorType for MockI2c {
    type Error = Disconnected;
}
impl I2c for MockI2c {
    fn transaction(
        &mut self,
        _: SevenBitAddress,
        ops: &mut [I2cOperation<'_>],
    ) -> Result<(), Self::Error> {
        let mut st = self.0.borrow_mut();
        if !st.connected {
            return Err(Disconnected);
        }
        for op in ops {
            if let I2cOperation::Write(b) = op {
                st.bytes += b.len();
            }
        }
        Ok(())
    }
}

#[test]
fn disconnected_mono_does_not_block_color_and_recovers_full_frame() {
    let color_bus = BusState::connected();
    let mut color = St7789::new(
        MockSpi(Rc::clone(&color_bus)),
        NoopDc,
        NoPin,
        St7789Config::square_240x240(),
    );
    color.init(&mut NoopDelay).unwrap();

    let mono_bus = BusState::connected();
    let mut mono = Ssd1306I2c::new(MockI2c(Rc::clone(&mono_bus)), OledConfig::ssd1306_128x64());
    mono.init().unwrap();

    let strip = vec![Rgb565::from_color(Color::rgb(0, 128, 255)); 240 * 16];
    let page = vec![0xA5u8; 128];

    // Disconnect mono display.
    mono_bus.borrow_mut().connected = false;
    assert!(mono.flush_page(0, 0, &page).is_err());
    let mono_bytes_while_disconnected = mono_bus.borrow().bytes;

    // Color display stays healthy and commits normally.
    let color_before = color_bus.borrow().bytes;
    color
        .flush(IRect::new(0, 0, 240, 16), &strip)
        .expect("healthy color display must keep presenting");
    assert!(color_bus.borrow().bytes > color_before);

    // Reconnect mono display: full 8-page sync succeeds and sends expected bytes.
    mono_bus.borrow_mut().connected = true;
    for p in 0..8u8 {
        mono.flush_page(p, 0, &page)
            .expect("recovered mono display must accept full frame");
    }
    assert!(mono_bus.borrow().bytes > mono_bytes_while_disconnected);
}
