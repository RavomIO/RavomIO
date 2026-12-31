//! `ravomio-hal`: `#![no_std]` `embedded-hal` 1.0 display drivers, open-drain `BitBangI2c`, and GPIO input pollers.
//!
//! Architecture-agnostic: compiles identically on ARM Cortex-M (`thumbv7m-none-eabi`,
//! `thumbv8m.main-none-eabi` such as STM32F103 / STM32C532) and RISC-V
//! (`riscv32imc-unknown-none-elf`, ESP32-C3 / CH32) with zero heap allocation.
//!
//! Included drivers and bus helpers:
//! - [`St7789`] / [`St7789Dma`]: SPI RGB565 TFT controllers implementing
//!   [`DisplaySink<Rgb565>`](ravomio_ui::DisplaySink),
//!   [`AsyncDisplaySink<Rgb565>`](ravomio_ui::accel::AsyncDisplaySink), and single-window
//!   multi-strip [`StreamingDisplaySink`] with small-packet FIFO fast path ([`DMA_MIN_BYTES`])
//! - [`adaptive_chunk_rows`], [`encode_rgb565_be`], [`swap_rgb565_be_in_place`], and
//!   [`init_csless_mode3_bus`]: chip-agnostic streaming and CS-less SPI Mode 3 startup helpers
//! - [`Ssd1306I2c`] / [`Ssd1306Spi`]: I2C & SPI 1-bit paged OLED controllers (0.96" SSD1306 and
//!   1.3" SH1106 / CH1116) implementing [`MonoPageSink`](ravomio_ui::MonoPageSink)
//! - [`BitBangI2c`]: open-drain GPIO `embedded_hal::i2c::I2c` master for boards where OLED `SDA`/`SCL`
//!   plug directly into arbitrary GPIO header pins (e.g. `PB2` / `PH2`)
//! - [`GpioKeypad`] & [`NoPin`]: edge-triggered GPIO button poller implementing [`InputSource`](ravomio_ui::pal::InputSource)

#![no_std]

pub mod runtime;

use core::convert::Infallible;
use core::fmt;

use embedded_hal::delay::DelayNs;
use embedded_hal::digital::{ErrorType as PinErrorType, InputPin, OutputPin};
use embedded_hal::i2c::{
    Error as I2cErrorTrait, ErrorKind as I2cErrorKind, ErrorType as I2cErrorType, I2c,
    NoAcknowledgeSource, Operation as I2cOperation, SevenBitAddress,
};
use embedded_hal::spi::SpiDevice;

use ravomio_ui::accel::AsyncDisplaySink;
use ravomio_ui::pal::{InputSource, PalEvent};
use ravomio_ui::pixel::{Color, Rgb565};
use ravomio_ui::render::{DisplaySink, MonoPageSink};
use ravomio_ui::{Canvas, DamageList, IRect, StripBuffer};

/// Hardware driver error distinguishing bus (SPI/I2C) and GPIO pin failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum HalError<B, P = Infallible> {
    /// SPI or I2C bus error.
    Bus(B),
    /// DC, RST, or button GPIO pin error.
    Pin(P),
}

impl<B: fmt::Display, P: fmt::Display> fmt::Display for HalError<B, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bus(e) => write!(f, "bus error: {e}"),
            Self::Pin(e) => write!(f, "pin error: {e}"),
        }
    }
}

impl<B, P> core::error::Error for HalError<B, P>
where
    B: fmt::Debug + fmt::Display,
    P: fmt::Debug + fmt::Display,
{
}

/// Dummy GPIO pin when a hardware line (such as `RST` or an unused keypad button) is hardwired.
///
/// When paired with [`GpioKeypad::new_active_low`], `NoPin` reads high (unpressed); when paired
/// with [`GpioKeypad::new_active_high`], use [`NoPinLow`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPin;

impl PinErrorType for NoPin {
    type Error = Infallible;
}

impl OutputPin for NoPin {
    #[inline]
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    #[inline]
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl InputPin for NoPin {
    #[inline]
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        Ok(true)
    }

    #[inline]
    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }
}

/// Dummy active-high input pin that always reads low (unpressed).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPinLow;

impl PinErrorType for NoPinLow {
    type Error = Infallible;
}

impl InputPin for NoPinLow {
    #[inline]
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    #[inline]
    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

/// Minimum payload size (in bytes) that uses DMA instead of direct blocking SPI FIFO writes.
///
/// Transfers up to `64` bytes (`<= 32` RGB565 pixels) fit inside a standard 64-byte hardware SPI
/// FIFO and bypass DMA descriptor setup overhead.
pub const DMA_MIN_BYTES: usize = 65;

/// Maximum RGB565 pixel count handled by the direct blocking SPI FIFO fast path (`32` px = `64` B).
pub const DMA_FIFO_MAX_PIXELS: usize = (DMA_MIN_BYTES - 1) / 2;

/// Dummy byte transmitted on MOSI-only during [`init_csless_mode3_bus`] to latch internal
/// SPI Mode 3 idle clock polarity (`CPOL = 1`) before muxing the `SCK` pin.
pub const CSLESS_MODE3_DUMMY_BYTE: u8 = 0x00;

/// Computes the adaptive strip height (in rows) for streaming a `rect_width × rect_height`
/// window through a pixel buffer holding `buf_pixels` pixels.
///
/// Formula: `((buf_pixels / rect_width).max(1)).min(rect_height)` when all inputs are non-zero,
/// or `0` if `buf_pixels == 0 || rect_width == 0 || rect_height == 0`.
///
/// For example, with a `3,408`-pixel (`284 × 12`) strip buffer:
/// - A `47 × 42` key dock computes `42` rows (flushes in 1 single burst).
/// - A `284 × 240` full screen computes `12` rows (20 exact strips).
/// - A rect wider than `buf_pixels` clamps to `1` row.
#[inline]
pub const fn adaptive_chunk_rows(
    buf_pixels: usize,
    rect_width: usize,
    rect_height: usize,
) -> usize {
    if buf_pixels == 0 || rect_width == 0 || rect_height == 0 {
        return 0;
    }
    let rows = buf_pixels / rect_width;
    let clamped_min = if rows == 0 { 1 } else { rows };
    if clamped_min > rect_height {
        rect_height
    } else {
        clamped_min
    }
}

/// Encodes `Rgb565` pixels into big-endian SPI wire bytes (`[hi, lo]`) inside `out`.
///
/// Packs `min(pixels.len(), out.len() / 2)` pixels and returns the number of bytes written.
#[inline]
pub fn encode_rgb565_be(pixels: &[Rgb565], out: &mut [u8]) -> usize {
    let (chunks, _) = out.as_chunks_mut::<2>();
    let count = pixels.len().min(chunks.len());
    for (&px, dst) in pixels[..count].iter().zip(&mut chunks[..count]) {
        *dst = px.to_be_bytes();
    }
    count * 2
}

/// Byte-swaps `Rgb565` pixels in place between host little-endian and big-endian SPI wire order.
#[inline]
pub fn swap_rgb565_be_in_place(pixels: &mut [Rgb565]) {
    for px in pixels {
        px.0 = px.0.swap_bytes();
    }
}

/// Chip-agnostic 3-step startup helper for CS-less SPI Mode 3 (`CPOL = 1, CPHA = 1`) displays
/// (e.g., ST7789 boards with hardwired `CS = GND`).
///
/// Enforces the exact sequence required so a CS-less panel never observes a spurious clock edge
/// during peripheral initialization:
/// 1. Drive `sck_pin` HIGH via [`OutputPin::set_high`] while it is still owned as a GPIO output.
/// 2. Invoke `init_mosi_only_and_send_dummy(CSLESS_MODE3_DUMMY_BYTE)` to bring up the SPI
///    peripheral in Mode 3 with `SCK` detached (MOSI-only) and transmit one dummy `0x00` byte,
///    stabilizing the peripheral's internal clock idle state (`CPOL = 1`).
///    Ownership of `sck_pin` remains held here throughout step 2 so it cannot be muxed early.
/// 3. Pass the MOSI-only SPI handle and `sck_pin` to `attach_sck_and_dma`, which atomically routes
///    `sck_pin` to the SPI clock output and attaches the DMA channel.
pub fn init_csless_mode3_bus<SCK, MosiSpi, Bus, BusErr>(
    mut sck_pin: SCK,
    init_mosi_only_and_send_dummy: impl FnOnce(u8) -> Result<MosiSpi, BusErr>,
    attach_sck_and_dma: impl FnOnce(MosiSpi, SCK) -> Result<Bus, BusErr>,
) -> Result<Bus, HalError<BusErr, SCK::Error>>
where
    SCK: OutputPin,
{
    sck_pin.set_high().map_err(HalError::Pin)?;
    let mosi_spi =
        init_mosi_only_and_send_dummy(CSLESS_MODE3_DUMMY_BYTE).map_err(HalError::Bus)?;
    attach_sck_and_dma(mosi_spi, sck_pin).map_err(HalError::Bus)
}

/// Indicates which bus transfer path handled a streaming burst on [`St7789Dma`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DmaDispatch {
    /// Zero pixels or bytes were provided; no bus activity occurred.
    Empty,
    /// Payload was below [`DMA_MIN_BYTES`] (`<= 64` B / `<= 32` px) and completed synchronously
    /// through the SPI FIFO (`write_blocking`); no `wait_dma_idle` is required.
    DirectFifo,
    /// Payload met or exceeded [`DMA_MIN_BYTES`] (`>= 65` B) and was submitted asynchronously over
    /// DMA; the caller must call `wait_dma_idle` before reusing the buffer or issuing commands.
    AsyncDma,
}

impl DmaDispatch {
    /// Returns `true` when an asynchronous DMA transfer is currently in flight.
    #[inline]
    pub const fn is_dma_in_flight(self) -> bool {
        matches!(self, Self::AsyncDma)
    }
}

/// Summary metrics returned by single-window multi-strip streaming helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct StreamWindowStats {
    /// Clipped window rectangle actually flushed (or union across multiple dirty rects).
    pub clipped: IRect,
    /// Total horizontal strips transmitted.
    pub strips: u32,
    /// Total RGB565 pixels transmitted.
    pub pixels: u32,
    /// Number of strips sent via the synchronous small-packet FIFO path (`< DMA_MIN_BYTES`).
    pub direct_fifo_strips: u32,
    /// Number of strips sent asynchronously via DMA (`>= DMA_MIN_BYTES`).
    pub dma_strips: u32,
    /// Number of strips rendered by the CPU while a previous DMA burst was in flight.
    pub overlapped_strips: u32,
}

/// Maximum parameter length allowed for a single vendor init command.
pub const ST7789_MAX_INIT_DATA_LEN: usize = 64;
/// Maximum post-command delay (ms) allowed for a single vendor init command.
pub const ST7789_MAX_INIT_DELAY_MS: u32 = 5_000;

/// Read-only ST7789 initialization command entry (`opcode`, parameter bytes, post-command delay).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct St7789InitCmd {
    pub cmd: u8,
    pub data: &'static [u8],
    pub delay_ms: u32,
}

/// Validation error returned before any SPI/GPIO activity when an init sequence is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum St7789InitError {
    /// Vendor command parameter slice exceeds [`ST7789_MAX_INIT_DATA_LEN`].
    DataTooLong { cmd: u8, len: usize },
    /// Vendor command delay exceeds [`ST7789_MAX_INIT_DELAY_MS`].
    DelayTooLong { cmd: u8, delay_ms: u32 },
    /// Vendor sequence attempted to send a generic lifecycle command (`SWRESET`/`SLPOUT`/`DISPON`).
    ReservedCommand(u8),
}

impl fmt::Display for St7789InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DataTooLong { cmd, len } => {
                write!(f, "ST7789 init cmd 0x{cmd:02X} data too long: {len}")
            }
            Self::DelayTooLong { cmd, delay_ms } => {
                write!(f, "ST7789 init cmd 0x{cmd:02X} delay too long: {delay_ms}ms")
            }
            Self::ReservedCommand(cmd) => {
                write!(f, "ST7789 vendor init cannot override reserved cmd 0x{cmd:02X}")
            }
        }
    }
}

impl core::error::Error for St7789InitError {}

/// Error returned by [`St7789::init_with_sequence`] / [`St7789Dma::init_with_sequence`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum St7789InitRunError<B, P = Infallible> {
    Invalid(St7789InitError),
    Hal(HalError<B, P>),
}

impl<B: fmt::Display, P: fmt::Display> fmt::Display for St7789InitRunError<B, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(e) => write!(f, "{e}"),
            Self::Hal(e) => write!(f, "{e}"),
        }
    }
}

impl<B, P> core::error::Error for St7789InitRunError<B, P>
where
    B: fmt::Debug + fmt::Display,
    P: fmt::Debug + fmt::Display,
{
}

/// Separates generic ST7789 reset/sleep/display-on timing from vendor-specific init overrides.
///
/// Execution order:
/// 1. Hardware reset (`reset_low_ms`, `reset_high_ms`)
/// 2. `SWRESET` (`0x01`) + `swreset_delay_ms`
/// 3. `SLPOUT` (`0x11`) + `slpout_delay_ms`
/// 4. `COLMOD` (`0x3A`, `0x55`), `MADCTL` (`0x36`, `config.madctl`), `INVON`/`INVOFF`
/// 5. `vendor_cmds` (read-only panel-specific overrides, validated before any bus write)
/// 6. `NORON` (`0x13`) + `noron_delay_ms`
/// 7. `DISPON` (`0x29`) + `dispon_delay_ms`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct St7789InitSequence {
    pub reset_low_ms: u32,
    pub reset_high_ms: u32,
    pub swreset_delay_ms: u32,
    pub slpout_delay_ms: u32,
    pub noron_delay_ms: u32,
    pub dispon_delay_ms: u32,
    pub vendor_cmds: &'static [St7789InitCmd],
}

impl St7789InitSequence {
    /// Default CATCAT ST7789 timing with no vendor command overrides.
    pub const DEFAULT_CATCAT: Self = Self {
        reset_low_ms: 10,
        reset_high_ms: 120,
        swreset_delay_ms: 150,
        slpout_delay_ms: 120,
        noron_delay_ms: 10,
        dispon_delay_ms: 20,
        vendor_cmds: &[],
    };

    /// Validates all vendor override entries before any GPIO toggle or SPI write occurs.
    pub const fn validate(&self) -> Result<(), St7789InitError> {
        let mut i = 0;
        while i < self.vendor_cmds.len() {
            let entry = self.vendor_cmds[i];
            if matches!(entry.cmd, 0x01 | 0x11 | 0x29) {
                return Err(St7789InitError::ReservedCommand(entry.cmd));
            }
            if entry.data.len() > ST7789_MAX_INIT_DATA_LEN {
                return Err(St7789InitError::DataTooLong {
                    cmd: entry.cmd,
                    len: entry.data.len(),
                });
            }
            if entry.delay_ms > ST7789_MAX_INIT_DELAY_MS {
                return Err(St7789InitError::DelayTooLong {
                    cmd: entry.cmd,
                    delay_ms: entry.delay_ms,
                });
            }
            i += 1;
        }
        Ok(())
    }
}

/// Panel geometry, GRAM offset, and orientation settings for [`St7789`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct St7789Config {
    pub width: i32,
    pub height: i32,
    /// Column offset into ST7789's 240×320 internal GRAM.
    pub x_offset: u16,
    /// Row offset into ST7789's 240×320 internal GRAM.
    pub y_offset: u16,
    /// `MADCTL` (`0x36`) scan direction / RGB order byte.
    pub madctl: u8,
    /// Enable `INVON` (`0x21`), required by most IPS ST7789 panels.
    pub invert_colors: bool,
}

impl St7789Config {
    /// CATCAT-class 284×240 landscape IPS ST7789 (`x_offset = 18`, `MADCTL = 0x60`, `INVON`).
    pub const fn catcat_284x240() -> Self {
        Self {
            width: 284,
            height: 240,
            x_offset: 18,
            y_offset: 0,
            madctl: 0x60,
            invert_colors: true,
        }
    }

    /// Full 320×240 landscape ST7789 (`x_offset = 0`, `y_offset = 0`, `MADCTL = 0x60`).
    pub const fn landscape_320x240() -> Self {
        Self {
            width: 320,
            height: 240,
            x_offset: 0,
            y_offset: 0,
            madctl: 0x60,
            invert_colors: true,
        }
    }

    /// Common 240×240 square IPS ST7789 (`0, 0`).
    pub const fn square_240x240() -> Self {
        Self {
            width: 240,
            height: 240,
            x_offset: 0,
            y_offset: 0,
            madctl: 0x00,
            invert_colors: true,
        }
    }

    /// Physical pixel bounds (`0..width × 0..height`).
    #[inline]
    pub const fn bounds(self) -> IRect {
        IRect::new(0, 0, self.width, self.height)
    }

    /// Computes adaptive strip height for `rect` (clipped to [`Self::bounds`]) given `buf_pixels`.
    #[inline]
    pub const fn chunk_rows(self, buf_pixels: usize, rect: IRect) -> usize {
        let clipped = rect.intersect(self.bounds());
        if clipped.is_empty() {
            return 0;
        }
        adaptive_chunk_rows(buf_pixels, clipped.width() as usize, clipped.height() as usize)
    }
}

/// Zero-heap ST7789 SPI RGB565 display driver implementing [`DisplaySink<Rgb565>`].
pub struct St7789<SPI, DC, RST = NoPin> {
    spi: SPI,
    dc: DC,
    rst: RST,
    config: St7789Config,
}

impl<SPI, DC> St7789<SPI, DC, NoPin> {
    /// Creates an ST7789 driver without a software-controlled `RST` pin.
    pub const fn without_rst(spi: SPI, dc: DC, config: St7789Config) -> Self {
        Self {
            spi,
            dc,
            rst: NoPin,
            config,
        }
    }
}

impl<SPI, DC, RST> St7789<SPI, DC, RST> {
    /// Creates an ST7789 driver with SPI device, `DC` pin, `RST` pin, and panel config.
    pub const fn new(spi: SPI, dc: DC, rst: RST, config: St7789Config) -> Self {
        Self {
            spi,
            dc,
            rst,
            config,
        }
    }

    /// Panel configuration.
    #[inline]
    pub const fn config(&self) -> St7789Config {
        self.config
    }

    /// Physical screen bounds.
    #[inline]
    pub const fn bounds(&self) -> IRect {
        self.config.bounds()
    }

    /// Releases the underlying `(spi, dc, rst)` peripherals.
    #[inline]
    pub fn into_parts(self) -> (SPI, DC, RST) {
        (self.spi, self.dc, self.rst)
    }
}

impl<SPI, DC, RST, PinErr> St7789<SPI, DC, RST>
where
    SPI: SpiDevice<u8>,
    DC: OutputPin<Error = PinErr>,
    RST: OutputPin<Error = PinErr>,
{
    /// Resets and initializes the ST7789 into 16-bit RGB565 active display mode using
    /// [`St7789InitSequence::DEFAULT_CATCAT`].
    pub fn init(&mut self, delay: &mut impl DelayNs) -> Result<(), HalError<SPI::Error, PinErr>> {
        self.run_init_sequence(delay, &St7789InitSequence::DEFAULT_CATCAT)
    }

    /// Validates and executes a panel-specific initialization sequence.
    ///
    /// Returns [`St7789InitRunError::Invalid`] without touching GPIO or SPI if validation fails.
    /// Aborts immediately on any mid-sequence failure so `NORON`/`DISPON` are not sent.
    pub fn init_with_sequence(
        &mut self,
        delay: &mut impl DelayNs,
        seq: &St7789InitSequence,
    ) -> Result<(), St7789InitRunError<SPI::Error, PinErr>> {
        seq.validate().map_err(St7789InitRunError::Invalid)?;
        self.run_init_sequence(delay, seq)
            .map_err(St7789InitRunError::Hal)
    }

    fn run_init_sequence(
        &mut self,
        delay: &mut impl DelayNs,
        seq: &St7789InitSequence,
    ) -> Result<(), HalError<SPI::Error, PinErr>> {
        self.rst.set_low().map_err(HalError::Pin)?;
        delay.delay_ms(seq.reset_low_ms);
        self.rst.set_high().map_err(HalError::Pin)?;
        delay.delay_ms(seq.reset_high_ms);

        self.write_cmd(0x01, &[])?; // SWRESET
        delay.delay_ms(seq.swreset_delay_ms);
        self.write_cmd(0x11, &[])?; // SLPOUT
        delay.delay_ms(seq.slpout_delay_ms);
        self.write_cmd(0x3A, &[0x55])?; // COLMOD: 16bpp RGB565
        self.write_cmd(0x36, &[self.config.madctl])?; // MADCTL
        self.write_cmd(
            if self.config.invert_colors {
                0x21
            } else {
                0x20
            },
            &[],
        )?;
        for entry in seq.vendor_cmds {
            self.write_cmd(entry.cmd, entry.data)?;
            if entry.delay_ms > 0 {
                delay.delay_ms(entry.delay_ms);
            }
        }
        self.write_cmd(0x13, &[])?; // NORON
        delay.delay_ms(seq.noron_delay_ms);
        self.write_cmd(0x29, &[])?; // DISPON
        delay.delay_ms(seq.dispon_delay_ms);
        Ok(())
    }

    fn write_cmd(&mut self, cmd: u8, data: &[u8]) -> Result<(), HalError<SPI::Error, PinErr>> {
        self.dc.set_low().map_err(HalError::Pin)?;
        self.spi.write(&[cmd]).map_err(HalError::Bus)?;
        if !data.is_empty() {
            self.dc.set_high().map_err(HalError::Pin)?;
            self.spi.write(data).map_err(HalError::Bus)?;
        }
        Ok(())
    }

    fn set_address_window(&mut self, rect: IRect) -> Result<(), HalError<SPI::Error, PinErr>> {
        let xs = (rect.x0 as u16).saturating_add(self.config.x_offset);
        let xe = ((rect.x1 - 1) as u16).saturating_add(self.config.x_offset);
        let ys = (rect.y0 as u16).saturating_add(self.config.y_offset);
        let ye = ((rect.y1 - 1) as u16).saturating_add(self.config.y_offset);

        let caset = [
            (xs >> 8) as u8,
            (xs & 0xFF) as u8,
            (xe >> 8) as u8,
            (xe & 0xFF) as u8,
        ];
        let raset = [
            (ys >> 8) as u8,
            (ys & 0xFF) as u8,
            (ye >> 8) as u8,
            (ye & 0xFF) as u8,
        ];
        self.write_cmd(0x2A, &caset)?; // CASET
        self.write_cmd(0x2B, &raset)?; // RASET
        Ok(())
    }

    /// Clips `rect` to display bounds; if non-empty, sends `CASET`, `RASET`, `RAMWR` (`0x2C`),
    /// leaves `DC` high for subsequent [`Self::write_pixels`] bursts, and returns the clipped rect.
    pub fn begin_window(&mut self, rect: IRect) -> Result<IRect, HalError<SPI::Error, PinErr>> {
        let clipped = rect.intersect(self.config.bounds());
        if clipped.is_empty() {
            return Ok(clipped);
        }
        self.set_address_window(clipped)?;
        self.dc.set_low().map_err(HalError::Pin)?;
        self.spi.write(&[0x2C]).map_err(HalError::Bus)?;
        self.dc.set_high().map_err(HalError::Pin)?;
        Ok(clipped)
    }

    /// Streams big-endian RGB565 pixels while `DC` remains high (after [`Self::begin_window`]).
    ///
    /// Uses a 64-byte stack buffer for transfers of `<= 32` pixels and a 512-byte stack buffer
    /// for larger bursts, avoiding 512-byte stack zero-initialization on tiny spans.
    pub fn write_pixels(&mut self, pixels: &[Rgb565]) -> Result<(), HalError<SPI::Error, PinErr>> {
        if pixels.is_empty() {
            return Ok(());
        }
        if pixels.len() <= DMA_FIFO_MAX_PIXELS {
            let mut chunk = [0u8; 64];
            let filled = encode_rgb565_be(pixels, &mut chunk);
            self.spi.write(&chunk[..filled]).map_err(HalError::Bus)
        } else {
            self.write_pixels_large(pixels)
        }
    }

    /// Streams `rect` inside a single `CASET + RASET + RAMWR` window using adaptive strip chunking.
    ///
    /// If `rect` clips to empty or `strip_buf` cannot hold a single row of the clipped window,
    /// returns empty stats without issuing any SPI commands.
    pub fn stream_window(
        &mut self,
        rect: IRect,
        strip_buf: &mut [Rgb565],
        mut render_strip: impl FnMut(IRect, &mut [Rgb565]),
    ) -> Result<StreamWindowStats, HalError<SPI::Error, PinErr>> {
        let clipped = rect.intersect(self.config.bounds());
        if clipped.is_empty() {
            return Ok(StreamWindowStats::default());
        }
        let width = clipped.width() as usize;
        let height = clipped.height() as usize;
        if strip_buf.len() < width {
            return Ok(StreamWindowStats::default());
        }

        self.begin_window(clipped)?;
        let chunk_rows = adaptive_chunk_rows(strip_buf.len(), width, height);
        let mut stats = StreamWindowStats {
            clipped,
            ..StreamWindowStats::default()
        };

        let mut y = clipped.y0;
        while y < clipped.y1 {
            let rows = chunk_rows.min((clipped.y1 - y) as usize);
            let pixel_count = width * rows;
            let stripe = IRect::new(clipped.x0, y, clipped.width(), rows as i32);
            render_strip(stripe, &mut strip_buf[..pixel_count]);
            self.write_pixels(&strip_buf[..pixel_count])?;
            stats.strips += 1;
            stats.pixels += pixel_count as u32;
            stats.direct_fifo_strips += 1;
            y += rows as i32;
        }
        Ok(stats)
    }

    #[inline(never)]
    fn write_pixels_large(&mut self, pixels: &[Rgb565]) -> Result<(), HalError<SPI::Error, PinErr>> {
        let mut chunk = [0u8; 512];
        let mut filled = 0usize;
        for &px in pixels {
            let [hi, lo] = px.to_be_bytes();
            chunk[filled] = hi;
            chunk[filled + 1] = lo;
            filled += 2;
            if filled == chunk.len() {
                self.spi.write(&chunk).map_err(HalError::Bus)?;
                filled = 0;
            }
        }
        if filled > 0 {
            self.spi.write(&chunk[..filled]).map_err(HalError::Bus)?;
        }
        Ok(())
    }

    fn flush_clipped_rows(
        &mut self,
        rect: IRect,
        clipped: IRect,
        src_w: usize,
        pixels: &[Rgb565],
        chunk: &mut [u8],
    ) -> Result<(), HalError<SPI::Error, PinErr>> {
        let x_skip = (clipped.x0 - rect.x0) as usize;
        let row_len = clipped.width() as usize;
        let mut filled = 0usize;
        for y in clipped.y0..clipped.y1 {
            let row_idx = (y - rect.y0) as usize;
            let start = row_idx * src_w + x_skip;
            for &px in &pixels[start..start + row_len] {
                let [hi, lo] = px.to_be_bytes();
                chunk[filled] = hi;
                chunk[filled + 1] = lo;
                filled += 2;
                if filled == chunk.len() {
                    self.spi.write(chunk).map_err(HalError::Bus)?;
                    filled = 0;
                }
            }
        }
        if filled > 0 {
            self.spi.write(&chunk[..filled]).map_err(HalError::Bus)?;
        }
        Ok(())
    }
}

impl<SPI, DC, RST, PinErr> DisplaySink<Rgb565> for St7789<SPI, DC, RST>
where
    SPI: SpiDevice<u8>,
    DC: OutputPin<Error = PinErr>,
    RST: OutputPin<Error = PinErr>,
{
    type Error = HalError<SPI::Error, PinErr>;

    fn flush(&mut self, rect: IRect, pixels: &[Rgb565]) -> Result<(), Self::Error> {
        let src_w = rect.width() as usize;
        let needed = src_w.saturating_mul(rect.height() as usize);
        if rect.is_empty() || pixels.len() < needed {
            return Ok(());
        }
        let clipped = self.begin_window(rect)?;
        if clipped.is_empty() {
            return Ok(());
        }

        if clipped == rect {
            self.write_pixels(&pixels[..needed])
        } else {
            let visible = (clipped.width() as usize).saturating_mul(clipped.height() as usize);
            if visible <= 32 {
                let mut chunk = [0u8; 64];
                self.flush_clipped_rows(rect, clipped, src_w, pixels, &mut chunk)
            } else {
                let mut chunk = [0u8; 512];
                self.flush_clipped_rows(rect, clipped, src_w, pixels, &mut chunk)
            }
        }
    }
}

/// Non-blocking SPI DMA bus abstraction for ping-pong double-strip streaming ([`St7789Dma`]).
///
/// Maps directly onto MCU peripheral DMA channels (`STM32 GPDMA/DMA1`, `ESP32 GDMA`, `RP2040 DMA`):
/// - [`Self::write_blocking`] transmits short command headers (`CASET`, `RASET`, `RAMWR`) and
///   small pixel bursts (`< DMA_MIN_BYTES`, i.e., `<= 64` bytes) via the hardware SPI FIFO.
/// - [`Self::start_dma_rgb565_be`] kicks off non-blocking big-endian 16-bit DMA transfer of `pixels`
///   (many SPI peripherals support hardware 16-bit byte-swap `DATASIZE=16bit` with zero copy!).
/// - [`Self::start_dma_tx`] kicks off non-blocking DMA transfer of pre-encoded big-endian bytes
///   (for byte-oriented DMA controllers such as ESP32 GDMA; defaults to [`Self::write_blocking`]
///   for backward compatibility).
/// - [`Self::wait_dma_idle`] blocks only if the previous strip's DMA is still shifting out.
pub trait AsyncSpiDma {
    type Error;

    /// Synchronously transmits a short command/parameter slice or small FIFO pixel burst.
    fn write_blocking(&mut self, bytes: &[u8]) -> Result<(), Self::Error>;

    /// Begins an asynchronous DMA transfer of `pixels` (`RGB565` big-endian wire order).
    ///
    /// `pixels` is guaranteed by [`ravomio_ui::render_strips_dma_ping_pong`] and
    /// [`stream_strips_ping_pong`] to stay valid and immutable until [`Self::wait_dma_idle`] returns.
    fn start_dma_rgb565_be(&mut self, pixels: &[Rgb565]) -> Result<(), Self::Error>;

    /// Begins an asynchronous DMA transfer of pre-encoded big-endian bytes (e.g., an aligned
    /// DMA TX buffer packed by [`encode_rgb565_be`]).
    ///
    /// `bytes` is guaranteed to remain valid and immutable until [`Self::wait_dma_idle`] returns.
    ///
    /// Defaults to [`Self::write_blocking`] so existing implementations stay source-compatible;
    /// byte-oriented DMA buses should override this to launch a non-blocking DMA transfer.
    fn start_dma_tx(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        self.write_blocking(bytes)
    }

    /// Waits for any in-flight DMA burst started by [`Self::start_dma_rgb565_be`] or
    /// [`Self::start_dma_tx`] to finish.
    fn wait_dma_idle(&mut self) -> Result<(), Self::Error>;
}

/// Single-window multi-strip streaming extension for [`AsyncDisplaySink<Rgb565>`] drivers.
///
/// Unlike [`AsyncDisplaySink::start_dma`], which resends `CASET + RASET + RAMWR` on every strip,
/// a [`StreamingDisplaySink`] opens one hardware address window per dirty rectangle via
/// [`Self::begin_window`] and streams contiguous strips through [`Self::write_window_strip`].
pub trait StreamingDisplaySink: AsyncDisplaySink<Rgb565> {
    /// Physical pixel bounds of the display (`0..width × 0..height`).
    fn bounds(&self) -> IRect;

    /// Clips `rect` to display bounds; if non-empty, sends `CASET + RASET + RAMWR` once and leaves
    /// the bus/DC configured for contiguous pixel bursts.
    fn begin_window(&mut self, rect: IRect) -> Result<IRect, Self::Error>;

    /// Streams one contiguous strip of `Rgb565` pixels inside the currently open window.
    ///
    /// Strips smaller than [`DMA_MIN_BYTES`] (`<= 32` px / `<= 64` B) take the synchronous FIFO
    /// fast path ([`DmaDispatch::DirectFifo`]); larger strips launch asynchronously over DMA
    /// ([`DmaDispatch::AsyncDma`]).
    fn write_window_strip(&mut self, pixels: &[Rgb565]) -> Result<DmaDispatch, Self::Error>;
}

/// Streams a single dirty `rect` across multiple strips inside ONE `CASET + RASET + RAMWR` window
/// using ping-pong double buffers (`buf_a`, `buf_b`) over any [`StreamingDisplaySink`].
///
/// - Strip height is chosen via [`adaptive_chunk_rows`] so narrow dirty rects (e.g. a `47 × 42`
///   key dock inside a `3,408`-pixel buffer) flush in a single burst.
/// - CPU rendering of strip `N + 1` overlaps DMA transmission of strip `N`.
/// - Strips handled synchronously via [`DmaDispatch::DirectFifo`] skip redundant waits/swaps.
pub fn stream_strips_ping_pong<S, F>(
    sink: &mut S,
    rect: IRect,
    buf_a: &mut [Rgb565],
    buf_b: &mut [Rgb565],
    mut render_strip: F,
) -> Result<StreamWindowStats, S::Error>
where
    S: StreamingDisplaySink,
    F: FnMut(IRect, &mut [Rgb565]),
{
    let budget = buf_a.len().min(buf_b.len());
    let clipped = rect.intersect(sink.bounds());
    if clipped.is_empty() {
        return Ok(StreamWindowStats::default());
    }
    let width = clipped.width() as usize;
    let height = clipped.height() as usize;
    if budget < width {
        return Ok(StreamWindowStats::default());
    }

    let opened = sink.begin_window(clipped)?;
    if opened.is_empty() {
        return Ok(StreamWindowStats::default());
    }

    let chunk_rows = adaptive_chunk_rows(budget, width, height);
    let mut stats = StreamWindowStats {
        clipped: opened,
        ..StreamWindowStats::default()
    };

    let mut use_b = false;
    let mut dma_in_flight = false;
    let mut y = opened.y0;

    while y < opened.y1 {
        let rows = chunk_rows.min((opened.y1 - y) as usize);
        let pixel_count = width * rows;
        let stripe = IRect::new(opened.x0, y, opened.width(), rows as i32);

        let dispatch = if use_b {
            render_strip(stripe, &mut buf_b[..pixel_count]);
            if dma_in_flight {
                stats.overlapped_strips += 1;
                sink.wait_dma_idle()?;
            }
            sink.write_window_strip(&buf_b[..pixel_count])?
        } else {
            render_strip(stripe, &mut buf_a[..pixel_count]);
            if dma_in_flight {
                stats.overlapped_strips += 1;
                sink.wait_dma_idle()?;
            }
            sink.write_window_strip(&buf_a[..pixel_count])?
        };

        stats.strips += 1;
        stats.pixels += pixel_count as u32;
        match dispatch {
            DmaDispatch::Empty => {
                dma_in_flight = false;
            }
            DmaDispatch::DirectFifo => {
                stats.direct_fifo_strips += 1;
                dma_in_flight = false;
            }
            DmaDispatch::AsyncDma => {
                stats.dma_strips += 1;
                dma_in_flight = true;
                use_b = !use_b;
            }
        }
        y += rows as i32;
    }

    if dma_in_flight {
        sink.wait_dma_idle()?;
    }

    Ok(stats)
}

/// Streams all dirty rectangles in `damage` over a [`StreamingDisplaySink`], issuing only ONE
/// `CASET + RASET + RAMWR` window per dirty rectangle and overlapping CPU rendering with DMA.
pub fn stream_damage_ping_pong<const N: usize, S, F>(
    sink: &mut S,
    damage: &DamageList<N>,
    clear_color: Color,
    buf_a: &mut [Rgb565],
    buf_b: &mut [Rgb565],
    mut draw: F,
) -> Result<StreamWindowStats, S::Error>
where
    S: StreamingDisplaySink,
    F: FnMut(&mut StripBuffer<'_, Rgb565>),
{
    let mut total = StreamWindowStats::default();
    for &dirty in damage.as_slice() {
        let part = stream_strips_ping_pong(sink, dirty, buf_a, buf_b, |stripe, pixels| {
            if let Some(mut canvas) = StripBuffer::new(stripe, pixels) {
                canvas.clear(clear_color);
                draw(&mut canvas);
            }
        })?;
        if !part.clipped.is_empty() {
            total.clipped = total.clipped.union(part.clipped);
        }
        total.strips += part.strips;
        total.pixels += part.pixels;
        total.direct_fifo_strips += part.direct_fifo_strips;
        total.dma_strips += part.dma_strips;
        total.overlapped_strips += part.overlapped_strips;
    }
    Ok(total)
}

/// Asynchronous DMA-capable ST7789 driver implementing [`AsyncDisplaySink<Rgb565>`] and
/// [`StreamingDisplaySink`] for [`ravomio_ui::render_strips_dma_ping_pong`],
/// [`ravomio_ui::render_strips_accelerated_dma`], and [`stream_strips_ping_pong`].
pub struct St7789Dma<DMA, DC, RST = NoPin> {
    dma_spi: DMA,
    dc: DC,
    rst: RST,
    config: St7789Config,
}

impl<DMA, DC> St7789Dma<DMA, DC, NoPin> {
    /// Creates an asynchronous DMA ST7789 driver without a software-controlled `RST` pin.
    pub const fn without_rst(dma_spi: DMA, dc: DC, config: St7789Config) -> Self {
        Self {
            dma_spi,
            dc,
            rst: NoPin,
            config,
        }
    }
}

impl<DMA, DC, RST> St7789Dma<DMA, DC, RST> {
    pub const fn new(dma_spi: DMA, dc: DC, rst: RST, config: St7789Config) -> Self {
        Self {
            dma_spi,
            dc,
            rst,
            config,
        }
    }

    /// Panel configuration.
    #[inline]
    pub const fn config(&self) -> St7789Config {
        self.config
    }

    #[inline]
    pub const fn bounds(&self) -> IRect {
        self.config.bounds()
    }

    #[inline]
    pub fn bus_mut(&mut self) -> &mut DMA {
        &mut self.dma_spi
    }

    /// Releases the underlying `(dma_spi, dc, rst)` peripherals.
    #[inline]
    pub fn into_parts(self) -> (DMA, DC, RST) {
        (self.dma_spi, self.dc, self.rst)
    }
}

impl<DMA, DC, RST, PinErr> St7789Dma<DMA, DC, RST>
where
    DMA: AsyncSpiDma,
    DC: OutputPin<Error = PinErr>,
    RST: OutputPin<Error = PinErr>,
{
    /// Resets and initializes the DMA ST7789 using [`St7789InitSequence::DEFAULT_CATCAT`].
    pub fn init(&mut self, delay: &mut impl DelayNs) -> Result<(), HalError<DMA::Error, PinErr>> {
        self.run_init_sequence(delay, &St7789InitSequence::DEFAULT_CATCAT)
    }

    /// Validates and executes a panel-specific initialization sequence over DMA SPI.
    pub fn init_with_sequence(
        &mut self,
        delay: &mut impl DelayNs,
        seq: &St7789InitSequence,
    ) -> Result<(), St7789InitRunError<DMA::Error, PinErr>> {
        seq.validate().map_err(St7789InitRunError::Invalid)?;
        self.run_init_sequence(delay, seq)
            .map_err(St7789InitRunError::Hal)
    }

    fn run_init_sequence(
        &mut self,
        delay: &mut impl DelayNs,
        seq: &St7789InitSequence,
    ) -> Result<(), HalError<DMA::Error, PinErr>> {
        self.rst.set_low().map_err(HalError::Pin)?;
        delay.delay_ms(seq.reset_low_ms);
        self.rst.set_high().map_err(HalError::Pin)?;
        delay.delay_ms(seq.reset_high_ms);
        self.write_cmd(0x01, &[])?;
        delay.delay_ms(seq.swreset_delay_ms);
        self.write_cmd(0x11, &[])?;
        delay.delay_ms(seq.slpout_delay_ms);
        self.write_cmd(0x3A, &[0x55])?;
        self.write_cmd(0x36, &[self.config.madctl])?;
        self.write_cmd(
            if self.config.invert_colors {
                0x21
            } else {
                0x20
            },
            &[],
        )?;
        for entry in seq.vendor_cmds {
            self.write_cmd(entry.cmd, entry.data)?;
            if entry.delay_ms > 0 {
                delay.delay_ms(entry.delay_ms);
            }
        }
        self.write_cmd(0x13, &[])?;
        delay.delay_ms(seq.noron_delay_ms);
        self.write_cmd(0x29, &[])?;
        delay.delay_ms(seq.dispon_delay_ms);
        Ok(())
    }

    fn write_cmd(&mut self, cmd: u8, data: &[u8]) -> Result<(), HalError<DMA::Error, PinErr>> {
        self.dc.set_low().map_err(HalError::Pin)?;
        self.dma_spi.write_blocking(&[cmd]).map_err(HalError::Bus)?;
        if !data.is_empty() {
            self.dc.set_high().map_err(HalError::Pin)?;
            self.dma_spi.write_blocking(data).map_err(HalError::Bus)?;
        }
        Ok(())
    }

    fn set_address_window(&mut self, rect: IRect) -> Result<(), HalError<DMA::Error, PinErr>> {
        let xs = (rect.x0 as u16).saturating_add(self.config.x_offset);
        let xe = ((rect.x1 - 1) as u16).saturating_add(self.config.x_offset);
        let ys = (rect.y0 as u16).saturating_add(self.config.y_offset);
        let ye = ((rect.y1 - 1) as u16).saturating_add(self.config.y_offset);
        self.write_cmd(
            0x2A,
            &[(xs >> 8) as u8, xs as u8, (xe >> 8) as u8, xe as u8],
        )?;
        self.write_cmd(
            0x2B,
            &[(ys >> 8) as u8, ys as u8, (ye >> 8) as u8, ye as u8],
        )?;
        Ok(())
    }

    /// Clips `rect` to display bounds; if non-empty, sends `CASET`, `RASET`, `RAMWR` (`0x2C`)
    /// once, leaves `DC` high for contiguous pixel streaming, and returns the clipped rectangle.
    ///
    /// The DMA bus must be idle before calling this method (call [`Self::wait_dma_idle`] first if
    /// a previous DMA burst may still be in flight).
    pub fn begin_window(&mut self, rect: IRect) -> Result<IRect, HalError<DMA::Error, PinErr>> {
        let clipped = rect.intersect(self.config.bounds());
        if clipped.is_empty() {
            return Ok(clipped);
        }
        self.set_address_window(clipped)?;
        self.dc.set_low().map_err(HalError::Pin)?;
        self.dma_spi
            .write_blocking(&[0x2C])
            .map_err(HalError::Bus)?;
        self.dc.set_high().map_err(HalError::Pin)?;
        Ok(clipped)
    }

    /// Waits for any in-flight DMA burst on the underlying bus to complete.
    #[inline]
    pub fn wait_dma_idle(&mut self) -> Result<(), HalError<DMA::Error, PinErr>> {
        self.dma_spi.wait_dma_idle().map_err(HalError::Bus)
    }

    /// Streams pre-encoded big-endian RGB565 bytes while `DC` remains high (after
    /// [`Self::begin_window`]).
    ///
    /// - `< DMA_MIN_BYTES` (`<= 64` B): writes synchronously through [`AsyncSpiDma::write_blocking`].
    /// - `>= DMA_MIN_BYTES` (`>= 65` B): submits asynchronously through [`AsyncSpiDma::start_dma_tx`].
    pub fn write_dma_bytes(
        &mut self,
        be_bytes: &[u8],
    ) -> Result<DmaDispatch, HalError<DMA::Error, PinErr>> {
        if be_bytes.is_empty() {
            return Ok(DmaDispatch::Empty);
        }
        if be_bytes.len() < DMA_MIN_BYTES {
            self.dma_spi
                .write_blocking(be_bytes)
                .map_err(HalError::Bus)?;
            Ok(DmaDispatch::DirectFifo)
        } else {
            self.dma_spi.start_dma_tx(be_bytes).map_err(HalError::Bus)?;
            Ok(DmaDispatch::AsyncDma)
        }
    }

    /// Streams `Rgb565` pixels while `DC` remains high (after [`Self::begin_window`]) via the
    /// 16-bit slice DMA path (`start_dma_rgb565_be`), falling back to blocking FIFO writes when
    /// `pixels.len() * 2 < DMA_MIN_BYTES` (`<= 32` px / `<= 64` B).
    pub fn write_pixels_dma(
        &mut self,
        pixels: &[Rgb565],
    ) -> Result<DmaDispatch, HalError<DMA::Error, PinErr>> {
        if pixels.is_empty() {
            return Ok(DmaDispatch::Empty);
        }
        if pixels.len().saturating_mul(2) < DMA_MIN_BYTES {
            let mut fifo = [0u8; 64];
            let byte_len = encode_rgb565_be(pixels, &mut fifo);
            self.dma_spi
                .write_blocking(&fifo[..byte_len])
                .map_err(HalError::Bus)?;
            Ok(DmaDispatch::DirectFifo)
        } else {
            self.dma_spi
                .start_dma_rgb565_be(pixels)
                .map_err(HalError::Bus)?;
            Ok(DmaDispatch::AsyncDma)
        }
    }

    /// Streams `Rgb565` pixels while `DC` remains high (after [`Self::begin_window`]) using a
    /// caller-supplied byte DMA buffer (`dma_buf`) for byte-oriented DMA controllers.
    ///
    /// - Small bursts (`pixels.len() * 2 < DMA_MIN_BYTES`, i.e., `<= 32` px / `<= 64` B) bypass
    ///   DMA setup completely and flush synchronously via [`AsyncSpiDma::write_blocking`].
    /// - Large bursts (`>= 65` B / `>= 33` px) pack big-endian RGB565 into `dma_buf` via
    ///   [`encode_rgb565_be`] and submit via [`AsyncSpiDma::start_dma_tx`].
    /// - If `pixels` exceeds `dma_buf.len() / 2`, intermediate chunks are drained with
    ///   [`Self::wait_dma_idle`] before reusing `dma_buf`; the returned [`DmaDispatch`] reflects
    ///   whether the final chunk remains in flight.
    pub fn write_dma_strip(
        &mut self,
        pixels: &[Rgb565],
        dma_buf: &mut [u8],
    ) -> Result<DmaDispatch, HalError<DMA::Error, PinErr>> {
        if pixels.is_empty() {
            return Ok(DmaDispatch::Empty);
        }
        if pixels.len().saturating_mul(2) < DMA_MIN_BYTES {
            let mut fifo = [0u8; 64];
            let byte_len = encode_rgb565_be(pixels, &mut fifo);
            self.dma_spi
                .write_blocking(&fifo[..byte_len])
                .map_err(HalError::Bus)?;
            return Ok(DmaDispatch::DirectFifo);
        }

        let cap_pixels = dma_buf.len() / 2;
        if cap_pixels == 0 {
            let mut fifo = [0u8; 64];
            for chunk in pixels.chunks(DMA_FIFO_MAX_PIXELS) {
                let byte_len = encode_rgb565_be(chunk, &mut fifo);
                self.dma_spi
                    .write_blocking(&fifo[..byte_len])
                    .map_err(HalError::Bus)?;
            }
            return Ok(DmaDispatch::DirectFifo);
        }

        if pixels.len() <= cap_pixels {
            let byte_len = encode_rgb565_be(pixels, dma_buf);
            self.dma_spi
                .start_dma_tx(&dma_buf[..byte_len])
                .map_err(HalError::Bus)?;
            return Ok(DmaDispatch::AsyncDma);
        }

        let mut chunks = pixels.chunks(cap_pixels).peekable();
        let mut last = DmaDispatch::Empty;
        while let Some(chunk) = chunks.next() {
            let byte_len = encode_rgb565_be(chunk, dma_buf);
            let dispatch = self.write_dma_bytes(&dma_buf[..byte_len])?;
            if chunks.peek().is_some() && dispatch.is_dma_in_flight() {
                self.wait_dma_idle()?;
            }
            last = dispatch;
        }
        Ok(last)
    }

    /// Streams `rect` inside a single `CASET + RASET + RAMWR` window using ping-pong `Rgb565`
    /// strip buffers (`buf_a`, `buf_b`).
    pub fn stream_window_ping_pong(
        &mut self,
        rect: IRect,
        buf_a: &mut [Rgb565],
        buf_b: &mut [Rgb565],
        render_strip: impl FnMut(IRect, &mut [Rgb565]),
    ) -> Result<StreamWindowStats, HalError<DMA::Error, PinErr>> {
        stream_strips_ping_pong(self, rect, buf_a, buf_b, render_strip)
    }

    /// Streams `rect` inside a single `CASET + RASET + RAMWR` window using a pixel scratch buffer
    /// and ping-pong byte DMA TX buffers (`dma_a`, `dma_b`) via [`AsyncSpiDma::start_dma_tx`].
    ///
    /// While `dma_a` (or `dma_b`) shifts out over SPI DMA, the CPU renders the next strip into
    /// `pixel_buf` and encodes big-endian bytes into the alternate DMA buffer. Strips smaller than
    /// [`DMA_MIN_BYTES`] (`<= 64` B) bypass DMA and flush synchronously via `write_blocking`.
    pub fn stream_window_bytes_ping_pong(
        &mut self,
        rect: IRect,
        pixel_buf: &mut [Rgb565],
        dma_a: &mut [u8],
        dma_b: &mut [u8],
        mut render_strip: impl FnMut(IRect, &mut [Rgb565]),
    ) -> Result<StreamWindowStats, HalError<DMA::Error, PinErr>> {
        let budget = pixel_buf.len().min(dma_a.len() / 2).min(dma_b.len() / 2);
        let clipped = rect.intersect(self.config.bounds());
        if clipped.is_empty() {
            return Ok(StreamWindowStats::default());
        }
        let width = clipped.width() as usize;
        let height = clipped.height() as usize;
        if budget < width {
            return Ok(StreamWindowStats::default());
        }

        self.begin_window(clipped)?;
        let chunk_rows = adaptive_chunk_rows(budget, width, height);
        let mut stats = StreamWindowStats {
            clipped,
            ..StreamWindowStats::default()
        };

        let mut use_b = false;
        let mut dma_in_flight = false;
        let mut y = clipped.y0;

        while y < clipped.y1 {
            let rows = chunk_rows.min((clipped.y1 - y) as usize);
            let pixel_count = width * rows;
            let stripe = IRect::new(clipped.x0, y, clipped.width(), rows as i32);

            render_strip(stripe, &mut pixel_buf[..pixel_count]);
            let dispatch = if use_b {
                let byte_len = encode_rgb565_be(&pixel_buf[..pixel_count], dma_b);
                if dma_in_flight {
                    stats.overlapped_strips += 1;
                    self.wait_dma_idle()?;
                }
                self.write_dma_bytes(&dma_b[..byte_len])?
            } else {
                let byte_len = encode_rgb565_be(&pixel_buf[..pixel_count], dma_a);
                if dma_in_flight {
                    stats.overlapped_strips += 1;
                    self.wait_dma_idle()?;
                }
                self.write_dma_bytes(&dma_a[..byte_len])?
            };

            stats.strips += 1;
            stats.pixels += pixel_count as u32;
            match dispatch {
                DmaDispatch::Empty => {
                    dma_in_flight = false;
                }
                DmaDispatch::DirectFifo => {
                    stats.direct_fifo_strips += 1;
                    dma_in_flight = false;
                }
                DmaDispatch::AsyncDma => {
                    stats.dma_strips += 1;
                    dma_in_flight = true;
                    use_b = !use_b;
                }
            }
            y += rows as i32;
        }

        if dma_in_flight {
            self.wait_dma_idle()?;
        }

        Ok(stats)
    }
}

impl<DMA, DC, RST, PinErr> AsyncDisplaySink<Rgb565> for St7789Dma<DMA, DC, RST>
where
    DMA: AsyncSpiDma,
    DC: OutputPin<Error = PinErr>,
    RST: OutputPin<Error = PinErr>,
{
    type Error = HalError<DMA::Error, PinErr>;

    fn start_dma(&mut self, rect: IRect, pixels: &[Rgb565]) -> Result<(), Self::Error> {
        let clipped = rect.intersect(self.config.bounds());
        if clipped.is_empty() {
            return Ok(());
        }
        let needed = (clipped.width() as usize) * (clipped.height() as usize);
        if pixels.len() < needed {
            return Ok(());
        }
        self.begin_window(clipped)?;
        self.write_pixels_dma(&pixels[..needed])?;
        Ok(())
    }

    fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
        St7789Dma::wait_dma_idle(self)
    }
}

impl<DMA, DC, RST, PinErr> StreamingDisplaySink for St7789Dma<DMA, DC, RST>
where
    DMA: AsyncSpiDma,
    DC: OutputPin<Error = PinErr>,
    RST: OutputPin<Error = PinErr>,
{
    #[inline]
    fn bounds(&self) -> IRect {
        St7789Dma::bounds(self)
    }

    #[inline]
    fn begin_window(&mut self, rect: IRect) -> Result<IRect, Self::Error> {
        St7789Dma::begin_window(self, rect)
    }

    #[inline]
    fn write_window_strip(&mut self, pixels: &[Rgb565]) -> Result<DmaDispatch, Self::Error> {
        St7789Dma::write_pixels_dma(self, pixels)
    }
}

/// Monochrome OLED controller IC variant (selects the matching internal DC-DC charge pump command).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum OledController {
    /// Solomon SSD1306 (0.91" / 0.96" OLEDs; uses `0x8D, 0x14` charge pump).
    Ssd1306,
    /// Sino Wealth SH1106 / Coreach CH1116 (1.3" OLEDs; 132×64 GRAM, uses `0xAD, 0x8B` DC-DC pump).
    Sh1106,
}

/// Configuration for 1-bit paged monochrome OLED controllers (SSD1306 / SH1106 / CH1116).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct OledConfig {
    /// Controller IC variant.
    pub controller: OledController,
    /// Active pixel width (typically `128`).
    pub width: u8,
    /// Active pixel height (`64` or `32`).
    pub height: u8,
    /// Hardware column offset (`0` for SSD1306, `2` for 1.3" SH1106 / CH1116 132×64 controller).
    pub column_offset: u8,
    /// 7-bit I2C slave address (`0x3C` or `0x3D`, ignored by SPI variant).
    pub i2c_addr: u8,
    /// Rotate panel 180 degrees (`0xA0`/`0xC0` instead of `0xA1`/`0xC8`).
    pub flip_180: bool,
}

impl OledConfig {
    /// Standard 0.96" 128×64 SSD1306 OLED (`column_offset = 0`, `0x3C`).
    pub const fn ssd1306_128x64() -> Self {
        Self {
            controller: OledController::Ssd1306,
            width: 128,
            height: 64,
            column_offset: 0,
            i2c_addr: 0x3C,
            flip_180: false,
        }
    }

    /// Standard 1.3" 128×64 SH1106 / CH1116 OLED (`column_offset = 2`, `0x3C`, `0xAD 0x8B` DC-DC).
    pub const fn sh1106_128x64() -> Self {
        Self {
            controller: OledController::Sh1106,
            width: 128,
            height: 64,
            column_offset: 2,
            i2c_addr: 0x3C,
            flip_180: false,
        }
    }

    /// Compact 0.91" 128×32 SSD1306 OLED (`column_offset = 0`, `0x3C`).
    pub const fn ssd1306_128x32() -> Self {
        Self {
            controller: OledController::Ssd1306,
            width: 128,
            height: 32,
            column_offset: 0,
            i2c_addr: 0x3C,
            flip_180: false,
        }
    }

    /// Returns a copy of this configuration rotated 180 degrees.
    #[inline]
    pub const fn with_flip_180(mut self, flip_180: bool) -> Self {
        self.flip_180 = flip_180;
        self
    }

    /// Physical pixel bounds (`0..width × 0..height`).
    #[inline]
    pub const fn bounds(self) -> IRect {
        IRect::new(0, 0, self.width as i32, self.height as i32)
    }

    fn init_sequence(self) -> [u8; 25] {
        let com_pins = if self.height == 32 { 0x02 } else { 0x12 };
        let (pump_cmd, pump_arg) = match self.controller {
            OledController::Ssd1306 => (0x8D, 0x14),
            OledController::Sh1106 => (0xAD, 0x8B),
        };
        let (seg_remap, com_scan) = if self.flip_180 {
            (0xA0, 0xC0)
        } else {
            (0xA1, 0xC8)
        };
        [
            0xAE, // Display OFF
            0xD5,
            0x80, // Clock divide ratio
            0xA8,
            self.height.saturating_sub(1), // Multiplex ratio
            0xD3,
            0x00, // Display offset = 0
            0x40, // Start line = 0
            pump_cmd,
            pump_arg, // Internal charge pump / DC-DC enable
            0x20,
            0x02, // Page addressing mode (SSD1306; benign NOP on SH1106 which defaults to page mode)
            seg_remap, // Segment remap
            com_scan, // COM output scan direction
            0xDA,
            com_pins, // COM pins hardware config
            0x81,
            0xCF, // Contrast
            0xD9,
            0xF1, // Pre-charge period
            0xDB,
            0x40, // VCOMH deselect level
            0xA4, // Entire display ON from RAM
            0xA6, // Normal (non-inverted) display
            0xAF, // Display ON
        ]
    }
}

/// Clip helper shared by I2C and SPI paged OLED sinks.
fn clip_oled_page(config: OledConfig, page: u8, x0: i32, bytes: &[u8]) -> Option<(u8, &[u8])> {
    let max_pages = config.height / 8;
    if page >= max_pages || bytes.is_empty() {
        return None;
    }
    let width = config.width as i32;
    let x1 = x0.saturating_add(bytes.len().min(i32::MAX as usize) as i32);
    let cx0 = x0.max(0);
    let cx1 = x1.min(width);
    if cx0 >= cx1 {
        return None;
    }
    let start = (cx0 - x0) as usize;
    let len = (cx1 - cx0) as usize;
    let hw_col = (cx0 as u8).saturating_add(config.column_offset);
    Some((hw_col, &bytes[start..start + len]))
}

/// Zero-heap I2C SSD1306 / SH1106 / CH1116 paged OLED driver implementing [`MonoPageSink`].
pub struct Ssd1306I2c<I2C> {
    i2c: I2C,
    config: OledConfig,
}

impl<I2C> Ssd1306I2c<I2C> {
    /// Creates an I2C OLED driver with the given `config`.
    pub const fn new(i2c: I2C, config: OledConfig) -> Self {
        Self { i2c, config }
    }

    /// OLED configuration.
    #[inline]
    pub const fn config(&self) -> OledConfig {
        self.config
    }

    /// Physical screen bounds.
    #[inline]
    pub const fn bounds(&self) -> IRect {
        self.config.bounds()
    }

    /// Borrows the underlying I2C bus.
    #[inline]
    pub fn bus_mut(&mut self) -> &mut I2C {
        &mut self.i2c
    }

    /// Releases the underlying I2C bus peripheral.
    #[inline]
    pub fn into_inner(self) -> I2C {
        self.i2c
    }
}

impl<I2C: I2c> Ssd1306I2c<I2C> {
    /// Sends the full SSD1306 / SH1106 / CH1116 initialization command stream over I2C.
    pub fn init(&mut self) -> Result<(), HalError<I2C::Error>> {
        let cmds = self.config.init_sequence();
        let mut pkt = [0u8; 26];
        pkt[0] = 0x00; // Co=0, D/C#=0 (command stream)
        pkt[1..26].copy_from_slice(&cmds);
        self.i2c
            .write(self.config.i2c_addr, &pkt)
            .map_err(HalError::Bus)
    }

    /// Sets the OLED internal display clock divide ratio / oscillator frequency (`0xD5`).
    ///
    /// `0x80` is power-on default (~100 Hz glass refresh); `0xF0` maximizes internal oscillator
    /// frequency with divide ratio 1 (~200+ Hz glass scan) for high-FPS animations.
    pub fn set_display_clock(&mut self, div_osc: u8) -> Result<(), HalError<I2C::Error>> {
        self.i2c
            .write(self.config.i2c_addr, &[0x00, 0xD5, div_osc])
            .map_err(HalError::Bus)
    }
}

impl<I2C: I2c> MonoPageSink for Ssd1306I2c<I2C> {
    type Error = HalError<I2C::Error>;

    fn flush_page(&mut self, page: u8, x0: i32, bytes: &[u8]) -> Result<(), Self::Error> {
        let Some((hw_col, slice)) = clip_oled_page(self.config, page, x0, bytes) else {
            return Ok(());
        };
        let addr_pkt = [
            0x00, // Command stream
            0xB0 | (page & 0x0F),
            hw_col & 0x0F,
            0x10 | ((hw_col >> 4) & 0x0F),
        ];
        self.i2c
            .write(self.config.i2c_addr, &addr_pkt)
            .map_err(HalError::Bus)?;

        // Stream data with 0x40 control prefix in 128-byte chunks (128x64 page = 1 I2C transaction).
        let mut data_pkt = [0u8; 129];
        data_pkt[0] = 0x40;
        for chunk in slice.chunks(128) {
            data_pkt[1..1 + chunk.len()].copy_from_slice(chunk);
            self.i2c
                .write(self.config.i2c_addr, &data_pkt[..1 + chunk.len()])
                .map_err(HalError::Bus)?;
        }
        Ok(())
    }
}

/// Zero-heap 4-wire SPI SSD1306 / SH1106 paged OLED driver implementing [`MonoPageSink`].
pub struct Ssd1306Spi<SPI, DC, RST = NoPin> {
    spi: SPI,
    dc: DC,
    rst: RST,
    config: OledConfig,
}

impl<SPI, DC> Ssd1306Spi<SPI, DC, NoPin> {
    /// Creates a 4-wire SPI OLED driver without a dedicated `RST` pin.
    pub const fn without_rst(spi: SPI, dc: DC, config: OledConfig) -> Self {
        Self {
            spi,
            dc,
            rst: NoPin,
            config,
        }
    }
}

impl<SPI, DC, RST> Ssd1306Spi<SPI, DC, RST> {
    /// Creates a 4-wire SPI OLED driver with `DC` and `RST` pins.
    pub const fn new(spi: SPI, dc: DC, rst: RST, config: OledConfig) -> Self {
        Self {
            spi,
            dc,
            rst,
            config,
        }
    }

    /// Physical screen bounds.
    #[inline]
    pub const fn bounds(&self) -> IRect {
        self.config.bounds()
    }

    /// Releases `(spi, dc, rst)`.
    #[inline]
    pub fn into_parts(self) -> (SPI, DC, RST) {
        (self.spi, self.dc, self.rst)
    }
}

impl<SPI, DC, RST, PinErr> Ssd1306Spi<SPI, DC, RST>
where
    SPI: SpiDevice<u8>,
    DC: OutputPin<Error = PinErr>,
    RST: OutputPin<Error = PinErr>,
{
    /// Resets and initializes the SPI OLED panel.
    pub fn init(&mut self, delay: &mut impl DelayNs) -> Result<(), HalError<SPI::Error, PinErr>> {
        self.rst.set_low().map_err(HalError::Pin)?;
        delay.delay_ms(10);
        self.rst.set_high().map_err(HalError::Pin)?;
        delay.delay_ms(10);

        let cmds = self.config.init_sequence();
        self.dc.set_low().map_err(HalError::Pin)?;
        self.spi.write(&cmds).map_err(HalError::Bus)
    }
}

impl<SPI, DC, RST, PinErr> MonoPageSink for Ssd1306Spi<SPI, DC, RST>
where
    SPI: SpiDevice<u8>,
    DC: OutputPin<Error = PinErr>,
    RST: OutputPin<Error = PinErr>,
{
    type Error = HalError<SPI::Error, PinErr>;

    fn flush_page(&mut self, page: u8, x0: i32, bytes: &[u8]) -> Result<(), Self::Error> {
        let Some((hw_col, slice)) = clip_oled_page(self.config, page, x0, bytes) else {
            return Ok(());
        };
        let cmds = [
            0xB0 | (page & 0x0F),
            hw_col & 0x0F,
            0x10 | ((hw_col >> 4) & 0x0F),
        ];
        self.dc.set_low().map_err(HalError::Pin)?;
        self.spi.write(&cmds).map_err(HalError::Bus)?;
        self.dc.set_high().map_err(HalError::Pin)?;
        self.spi.write(slice).map_err(HalError::Bus)
    }
}

/// Error returned by [`BitBangI2c`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BitBangI2cError {
    /// Target device did not ACK its 7-bit address byte.
    NackAddress,
    /// Target device did not ACK a payload byte.
    NackData,
    /// Open-drain `SCL` or `SDA` GPIO read/write error.
    Pin,
}

impl fmt::Display for BitBangI2cError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NackAddress => f.write_str("I2C address NACK"),
            Self::NackData => f.write_str("I2C data NACK"),
            Self::Pin => f.write_str("I2C open-drain GPIO error"),
        }
    }
}

impl core::error::Error for BitBangI2cError {}

impl I2cErrorTrait for BitBangI2cError {
    fn kind(&self) -> I2cErrorKind {
        match self {
            Self::NackAddress => I2cErrorKind::NoAcknowledge(NoAcknowledgeSource::Address),
            Self::NackData => I2cErrorKind::NoAcknowledge(NoAcknowledgeSource::Data),
            Self::Pin => I2cErrorKind::Other,
        }
    }
}

/// Open-drain GPIO `embedded_hal::i2c::I2c` master (`400 kHz` Fast-Mode capable).
///
/// Both `SCL` and `SDA` should be configured as open-drain outputs with pull-ups (external on the
/// OLED module and/or internal MCU pull-up). Releasing a line sets it high and reads back via [`InputPin`].
pub struct BitBangI2c<SCL, SDA, D> {
    scl: SCL,
    sda: SDA,
    delay: D,
    half_period_ns: u32,
    clock_stretch: bool,
}

impl<SCL, SDA, D> BitBangI2c<SCL, SDA, D> {
    /// Creates an open-drain software I2C master running at ~400 kHz (`half_period_ns = 1250`).
    pub const fn fast_mode_400khz(scl: SCL, sda: SDA, delay: D) -> Self {
        Self::with_half_period_ns(scl, sda, delay, 1250)
    }

    /// Creates an open-drain software I2C master running at ~100 kHz (`half_period_ns = 5000`).
    pub const fn standard_mode_100khz(scl: SCL, sda: SDA, delay: D) -> Self {
        Self::with_half_period_ns(scl, sda, delay, 5000)
    }

    /// Creates an open-drain software I2C master with an explicit half-clock delay in nanoseconds.
    pub const fn with_half_period_ns(scl: SCL, sda: SDA, delay: D, half_period_ns: u32) -> Self {
        Self {
            scl,
            sda,
            delay,
            half_period_ns,
            clock_stretch: true,
        }
    }

    /// Disables or enables `SCL` clock-stretching readback (disable when driving push-pull `SCL` to
    /// non-stretching slaves such as SSD1306 / SH1106 / CH1116 for maximum Fm+ throughput).
    #[inline]
    pub const fn with_clock_stretch(mut self, enabled: bool) -> Self {
        self.clock_stretch = enabled;
        self
    }

    /// Releases `(scl, sda, delay)`.
    #[inline]
    pub fn into_parts(self) -> (SCL, SDA, D) {
        (self.scl, self.sda, self.delay)
    }

    /// Adjusts the half-clock period in nanoseconds at runtime (e.g. switching 400 kHz <-> 1 MHz Fm+).
    #[inline]
    pub fn set_half_period_ns(&mut self, half_period_ns: u32) {
        self.half_period_ns = half_period_ns;
    }

    /// Current half-clock period in nanoseconds.
    #[inline]
    pub const fn half_period_ns(&self) -> u32 {
        self.half_period_ns
    }
}

impl<SCL, SDA, D> I2cErrorType for BitBangI2c<SCL, SDA, D> {
    type Error = BitBangI2cError;
}

impl<SCL, SDA, D> BitBangI2c<SCL, SDA, D>
where
    SCL: OutputPin + InputPin,
    SDA: OutputPin + InputPin,
    D: DelayNs,
{
    #[inline(always)]
    fn wait_half(&mut self) {
        if self.half_period_ns > 0 {
            self.delay.delay_ns(self.half_period_ns);
        }
    }

    #[inline(always)]
    fn scl_high(&mut self) -> Result<(), BitBangI2cError> {
        self.scl.set_high().map_err(|_| BitBangI2cError::Pin)?;
        if self.clock_stretch {
            for _ in 0..64 {
                if self.scl.is_high().map_err(|_| BitBangI2cError::Pin)? {
                    break;
                }
                self.wait_half();
            }
        }
        Ok(())
    }

    #[inline]
    fn scl_low(&mut self) -> Result<(), BitBangI2cError> {
        self.scl.set_low().map_err(|_| BitBangI2cError::Pin)
    }

    #[inline]
    fn sda_high(&mut self) -> Result<(), BitBangI2cError> {
        self.sda.set_high().map_err(|_| BitBangI2cError::Pin)
    }

    #[inline]
    fn sda_low(&mut self) -> Result<(), BitBangI2cError> {
        self.sda.set_low().map_err(|_| BitBangI2cError::Pin)
    }

    fn start_condition(&mut self) -> Result<(), BitBangI2cError> {
        self.sda_high()?;
        self.scl_high()?;
        self.wait_half();
        self.sda_low()?;
        self.wait_half();
        self.scl_low()?;
        Ok(())
    }

    fn stop_condition(&mut self) -> Result<(), BitBangI2cError> {
        self.scl_low()?;
        self.sda_low()?;
        self.wait_half();
        self.scl_high()?;
        self.wait_half();
        self.sda_high()?;
        self.wait_half();
        Ok(())
    }

    fn write_byte(&mut self, byte: u8) -> Result<bool, BitBangI2cError> {
        for bit in (0..8).rev() {
            if ((byte >> bit) & 1) != 0 {
                self.sda_high()?;
            } else {
                self.sda_low()?;
            }
            self.wait_half();
            self.scl_high()?;
            self.wait_half();
            self.scl_low()?;
        }
        // Release SDA for 9th clock ACK bit (ACK = low).
        self.sda_high()?;
        self.wait_half();
        self.scl_high()?;
        self.wait_half();
        let ack = self.sda.is_low().map_err(|_| BitBangI2cError::Pin)?;
        self.scl_low()?;
        Ok(ack)
    }

    fn read_byte(&mut self, send_ack: bool) -> Result<u8, BitBangI2cError> {
        self.sda_high()?;
        let mut value = 0u8;
        for _ in 0..8 {
            self.wait_half();
            self.scl_high()?;
            self.wait_half();
            if self.sda.is_high().map_err(|_| BitBangI2cError::Pin)? {
                value = (value << 1) | 1;
            } else {
                value <<= 1;
            }
            self.scl_low()?;
        }
        if send_ack {
            self.sda_low()?;
        } else {
            self.sda_high()?;
        }
        self.wait_half();
        self.scl_high()?;
        self.wait_half();
        self.scl_low()?;
        self.sda_high()?;
        Ok(value)
    }
}

impl<SCL, SDA, D> I2c<SevenBitAddress> for BitBangI2c<SCL, SDA, D>
where
    SCL: OutputPin + InputPin,
    SDA: OutputPin + InputPin,
    D: DelayNs,
{
    fn transaction(
        &mut self,
        address: SevenBitAddress,
        operations: &mut [I2cOperation<'_>],
    ) -> Result<(), Self::Error> {
        if operations.is_empty() {
            // Empty probe transaction (e.g. I2C bus scanner).
            self.start_condition()?;
            let ack = self.write_byte((address & 0x7F) << 1);
            let _ = self.stop_condition();
            return match ack {
                Ok(true) => Ok(()),
                Ok(false) => Err(BitBangI2cError::NackAddress),
                Err(e) => Err(e),
            };
        }

        let mut prev_is_read: Option<bool> = None;
        let result = (|| {
            for op in operations.iter_mut() {
                let is_read = matches!(op, I2cOperation::Read(_));
                if prev_is_read != Some(is_read) {
                    self.start_condition()?;
                    let addr_byte = ((address & 0x7F) << 1) | (is_read as u8);
                    if !self.write_byte(addr_byte)? {
                        return Err(BitBangI2cError::NackAddress);
                    }
                    prev_is_read = Some(is_read);
                }

                match op {
                    I2cOperation::Write(bytes) => {
                        for &b in *bytes {
                            if !self.write_byte(b)? {
                                return Err(BitBangI2cError::NackData);
                            }
                        }
                    }
                    I2cOperation::Read(buf) => {
                        let len = buf.len();
                        for (idx, slot) in buf.iter_mut().enumerate() {
                            *slot = self.read_byte(idx + 1 < len)?;
                        }
                    }
                }
            }
            Ok(())
        })();

        let stop_res = self.stop_condition();
        result.and(stop_res)
    }
}

/// Edge-triggered 3-button GPIO keypad (`NEXT`, `PREV`, `CONFIRM`) implementing [`InputSource`].
///
/// Unused pins can be substituted with [`NoPin`] (for active-low wiring) or [`NoPinLow`]
/// (for active-high wiring).
pub struct GpioKeypad<NEXT, PREV = NoPin, CONFIRM = NoPin> {
    next: NEXT,
    prev: PREV,
    confirm: CONFIRM,
    active_low: bool,
    held_mask: u8,
    pending: [Option<PalEvent>; 3],
    pending_head: u8,
    pending_len: u8,
}

impl<NEXT, PREV, CONFIRM> GpioKeypad<NEXT, PREV, CONFIRM> {
    /// Creates an active-low keypad (buttons wired to `GND` with internal pull-ups).
    pub const fn new_active_low(next: NEXT, prev: PREV, confirm: CONFIRM) -> Self {
        Self {
            next,
            prev,
            confirm,
            active_low: true,
            held_mask: 0,
            pending: [None; 3],
            pending_head: 0,
            pending_len: 0,
        }
    }

    /// Creates an active-high keypad (buttons wired to `VCC` with pull-downs).
    pub const fn new_active_high(next: NEXT, prev: PREV, confirm: CONFIRM) -> Self {
        Self {
            next,
            prev,
            confirm,
            active_low: false,
            held_mask: 0,
            pending: [None; 3],
            pending_head: 0,
            pending_len: 0,
        }
    }

    fn push_event(&mut self, ev: PalEvent) {
        if (self.pending_len as usize) < self.pending.len() {
            let slot = ((self.pending_head + self.pending_len) as usize) % self.pending.len();
            self.pending[slot] = Some(ev);
            self.pending_len += 1;
        }
    }

    fn pop_event(&mut self) -> Option<PalEvent> {
        if self.pending_len == 0 {
            return None;
        }
        let idx = self.pending_head as usize;
        let ev = self.pending[idx].take();
        self.pending_head = ((self.pending_head + 1) as usize % self.pending.len()) as u8;
        self.pending_len -= 1;
        ev
    }
}

impl<NEXT, PREV, CONFIRM> InputSource for GpioKeypad<NEXT, PREV, CONFIRM>
where
    NEXT: InputPin,
    PREV: InputPin,
    CONFIRM: InputPin,
{
    type Error = KeypadPinError;

    fn poll_event(&mut self) -> Result<Option<PalEvent>, Self::Error> {
        if let Some(ev) = self.pop_event() {
            return Ok(Some(ev));
        }

        let is_pressed = |high: bool, active_low: bool| if active_low { !high } else { high };
        let n = is_pressed(
            self.next.is_high().map_err(|_| KeypadPinError::NextPin)?,
            self.active_low,
        );
        let p = is_pressed(
            self.prev.is_high().map_err(|_| KeypadPinError::PrevPin)?,
            self.active_low,
        );
        let c = is_pressed(
            self.confirm
                .is_high()
                .map_err(|_| KeypadPinError::ConfirmPin)?,
            self.active_low,
        );

        let new_mask = (n as u8) | ((p as u8) << 1) | ((c as u8) << 2);
        let rising = new_mask & !self.held_mask;
        self.held_mask = new_mask;

        if (rising & 0b001) != 0 {
            self.push_event(PalEvent::FocusNext);
        }
        if (rising & 0b010) != 0 {
            self.push_event(PalEvent::FocusPrev);
        }
        if (rising & 0b100) != 0 {
            self.push_event(PalEvent::Confirm);
        }

        Ok(self.pop_event())
    }
}

/// Identifies which GPIO button failed during [`GpioKeypad::poll_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum KeypadPinError {
    NextPin,
    PrevPin,
    ConfirmPin,
}

impl fmt::Display for KeypadPinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NextPin => f.write_str("next button GPIO read error"),
            Self::PrevPin => f.write_str("prev button GPIO read error"),
            Self::ConfirmPin => f.write_str("confirm button GPIO read error"),
        }
    }
}

impl core::error::Error for KeypadPinError {}

#[cfg(test)]
mod st7789_init_tests {
    use super::*;
    use core::cell::{Cell, RefCell};
    use embedded_hal::spi::{ErrorType as SpiErrorType, Operation};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Event {
        RstLow,
        RstHigh,
        Cmd(u8),
        DataByte(u8),
        DelayMs(u32),
    }

    struct EventLog {
        items: [Option<Event>; 32],
        len: usize,
    }

    impl EventLog {
        const fn new() -> Self {
            Self {
                items: [None; 32],
                len: 0,
            }
        }

        fn push(&mut self, ev: Event) {
            self.items[self.len] = Some(ev);
            self.len += 1;
        }

        fn is_empty(&self) -> bool {
            self.len == 0
        }

        fn contains(&self, target: Event) -> bool {
            let mut i = 0;
            while i < self.len {
                if self.items[i] == Some(target) {
                    return true;
                }
                i += 1;
            }
            false
        }

        fn get(&self, idx: usize) -> Option<Event> {
            if idx < self.len {
                self.items[idx]
            } else {
                None
            }
        }

        fn last(&self) -> Option<Event> {
            if self.len > 0 {
                self.items[self.len - 1]
            } else {
                None
            }
        }

        fn as_slice(&self) -> &[Option<Event>] {
            &self.items[..self.len]
        }
    }

    struct MockSpi<'a> {
        dc_high: &'a Cell<bool>,
        events: &'a RefCell<EventLog>,
        fail_on_cmd: Option<u8>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct MockBusErr;

    impl fmt::Display for MockBusErr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("mock bus error")
        }
    }

    impl core::error::Error for MockBusErr {}

    impl embedded_hal::spi::Error for MockBusErr {
        fn kind(&self) -> embedded_hal::spi::ErrorKind {
            embedded_hal::spi::ErrorKind::Other
        }
    }

    impl SpiErrorType for MockSpi<'_> {
        type Error = MockBusErr;
    }

    impl SpiDevice<u8> for MockSpi<'_> {
        fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
            let mut log = self.events.borrow_mut();
            for op in operations {
                if let Operation::Write(bytes) = op {
                    if !self.dc_high.get() && bytes.len() == 1 {
                        let cmd = bytes[0];
                        log.push(Event::Cmd(cmd));
                        if self.fail_on_cmd == Some(cmd) {
                            return Err(MockBusErr);
                        }
                    } else {
                        for &b in *bytes {
                            log.push(Event::DataByte(b));
                        }
                    }
                }
            }
            Ok(())
        }
    }

    struct MockDc<'a> {
        high: &'a Cell<bool>,
    }

    impl PinErrorType for MockDc<'_> {
        type Error = Infallible;
    }

    impl OutputPin for MockDc<'_> {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            self.high.set(false);
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.high.set(true);
            Ok(())
        }
    }

    struct MockRst<'a> {
        events: &'a RefCell<EventLog>,
    }

    impl PinErrorType for MockRst<'_> {
        type Error = Infallible;
    }

    impl OutputPin for MockRst<'_> {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            self.events.borrow_mut().push(Event::RstLow);
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.events.borrow_mut().push(Event::RstHigh);
            Ok(())
        }
    }

    struct MockDelay<'a> {
        events: &'a RefCell<EventLog>,
    }

    impl DelayNs for MockDelay<'_> {
        fn delay_ns(&mut self, ns: u32) {
            self.events.borrow_mut().push(Event::DelayMs(ns / 1_000_000));
        }

        fn delay_ms(&mut self, ms: u32) {
            self.events.borrow_mut().push(Event::DelayMs(ms));
        }
    }

    #[test]
    fn default_catcat_preserves_existing_timing() {
        let dc_high = Cell::new(false);
        let events = RefCell::new(EventLog::new());
        let spi = MockSpi {
            dc_high: &dc_high,
            events: &events,
            fail_on_cmd: None,
        };
        let dc = MockDc { high: &dc_high };
        let rst = MockRst { events: &events };
        let mut delay = MockDelay { events: &events };
        let mut disp = St7789::new(spi, dc, rst, St7789Config::catcat_284x240());
        disp.init(&mut delay).unwrap();
        let expected = [
            Some(Event::RstLow),
            Some(Event::DelayMs(10)),
            Some(Event::RstHigh),
            Some(Event::DelayMs(120)),
            Some(Event::Cmd(0x01)),
            Some(Event::DelayMs(150)),
            Some(Event::Cmd(0x11)),
            Some(Event::DelayMs(120)),
            Some(Event::Cmd(0x3A)),
            Some(Event::DataByte(0x55)),
            Some(Event::Cmd(0x36)),
            Some(Event::DataByte(0x60)),
            Some(Event::Cmd(0x21)),
            Some(Event::Cmd(0x13)),
            Some(Event::DelayMs(10)),
            Some(Event::Cmd(0x29)),
            Some(Event::DelayMs(20)),
        ];
        assert_eq!(events.borrow().as_slice(), &expected);
    }

    #[test]
    fn compares_two_panel_modules_with_vendor_overrides() {
        static PANEL_B_CMDS: [St7789InitCmd; 2] = [
            St7789InitCmd {
                cmd: 0xB2,
                data: &[0x0C, 0x0C, 0x00, 0x33, 0x33],
                delay_ms: 5,
            },
            St7789InitCmd {
                cmd: 0xB7,
                data: &[0x35],
                delay_ms: 0,
            },
        ];
        const PANEL_B_SEQ: St7789InitSequence = St7789InitSequence {
            reset_low_ms: 20,
            reset_high_ms: 140,
            swreset_delay_ms: 160,
            slpout_delay_ms: 130,
            noron_delay_ms: 15,
            dispon_delay_ms: 25,
            vendor_cmds: &PANEL_B_CMDS,
        };

        let dc_high = Cell::new(false);
        let events = RefCell::new(EventLog::new());
        let spi = MockSpi {
            dc_high: &dc_high,
            events: &events,
            fail_on_cmd: None,
        };
        let dc = MockDc { high: &dc_high };
        let rst = MockRst { events: &events };
        let mut delay = MockDelay { events: &events };
        let mut disp = St7789::new(spi, dc, rst, St7789Config::square_240x240());
        disp.init_with_sequence(&mut delay, &PANEL_B_SEQ).unwrap();

        let log = events.borrow();
        assert!(log.contains(Event::Cmd(0xB2)));
        assert!(log.contains(Event::Cmd(0xB7)));
        assert_eq!(log.get(1), Some(Event::DelayMs(20)));
        assert_eq!(log.get(3), Some(Event::DelayMs(140)));
        assert_eq!(log.get(5), Some(Event::DelayMs(160)));
        assert_eq!(log.get(7), Some(Event::DelayMs(130)));
        assert_eq!(log.last(), Some(Event::DelayMs(25)));
    }

    #[test]
    fn rejects_invalid_vendor_sequence_without_sending() {
        static BAD_RESERVED: [St7789InitCmd; 1] = [St7789InitCmd {
            cmd: 0x29,
            data: &[],
            delay_ms: 0,
        }];
        const BAD_SEQ: St7789InitSequence = St7789InitSequence {
            vendor_cmds: &BAD_RESERVED,
            ..St7789InitSequence::DEFAULT_CATCAT
        };

        let dc_high = Cell::new(false);
        let events = RefCell::new(EventLog::new());
        let spi = MockSpi {
            dc_high: &dc_high,
            events: &events,
            fail_on_cmd: None,
        };
        let dc = MockDc { high: &dc_high };
        let rst = MockRst { events: &events };
        let mut delay = MockDelay { events: &events };
        let mut disp = St7789::new(spi, dc, rst, St7789Config::catcat_284x240());
        let err = disp.init_with_sequence(&mut delay, &BAD_SEQ).unwrap_err();
        assert_eq!(
            err,
            St7789InitRunError::Invalid(St7789InitError::ReservedCommand(0x29))
        );
        assert!(events.borrow().is_empty());
    }

    #[test]
    fn aborts_mid_sequence_without_sending_dispon() {
        static VENDOR: [St7789InitCmd; 1] = [St7789InitCmd {
            cmd: 0xB7,
            data: &[0x35],
            delay_ms: 0,
        }];
        const SEQ: St7789InitSequence = St7789InitSequence {
            vendor_cmds: &VENDOR,
            ..St7789InitSequence::DEFAULT_CATCAT
        };

        let dc_high = Cell::new(false);
        let events = RefCell::new(EventLog::new());
        let spi = MockSpi {
            dc_high: &dc_high,
            events: &events,
            fail_on_cmd: Some(0xB7),
        };
        let dc = MockDc { high: &dc_high };
        let rst = MockRst { events: &events };
        let mut delay = MockDelay { events: &events };
        let mut disp = St7789::new(spi, dc, rst, St7789Config::catcat_284x240());
        let err = disp.init_with_sequence(&mut delay, &SEQ).unwrap_err();
        assert_eq!(err, St7789InitRunError::Hal(HalError::Bus(MockBusErr)));
        let log = events.borrow();
        assert!(log.contains(Event::Cmd(0xB7)));
        assert!(!log.contains(Event::Cmd(0x13)));
        assert!(!log.contains(Event::Cmd(0x29)));
    }
}
