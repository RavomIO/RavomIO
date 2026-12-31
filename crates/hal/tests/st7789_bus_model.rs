//! Replayable host-side ST7789 command and pixel bus model.
//!
//! Simulates DC transitions, `CASET`/`RASET` address windows, continuous `RAMWR`
//! writes, and internal controller GRAM to verify sync (`St7789`) and DMA
//! (`St7789Dma`) drivers produce identical pixel output.

use core::convert::Infallible;
use std::cell::RefCell;
use std::rc::Rc;

use embedded_hal::digital::{ErrorType as PinErrorType, OutputPin};
use embedded_hal::spi::{ErrorType as SpiErrorType, Operation as SpiOp, SpiDevice};
use ravomio_hal::{AsyncSpiDma, St7789, St7789Config, St7789Dma, stream_strips_ping_pong};
use ravomio_ui::{DisplaySink, IRect, Rgb565};

#[derive(Debug, Clone, PartialEq, Eq)]
enum BusEvent {
    Dc(bool),
    Write(Vec<u8>),
    DmaWrite(Vec<u8>),
    WaitDma,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProtocolError {
    RamwrWithoutWindow,
    PixelWriteWithoutRamwr,
    InvalidWindowParamLen { cmd: u8, len: usize },
    InvalidWindowRange { cmd: u8, start: u16, end: u16 },
    OddPixelByteCount(usize),
    WindowOverflow { expected: usize, got: usize },
    BlockingWriteDuringDma,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControllerState {
    Idle,
    ExpectCaset,
    ExpectRaset,
    WritingRam,
}

struct St7789Controller {
    gram_w: usize,
    gram_h: usize,
    gram: Vec<Rgb565>,
    dc_high: bool,
    dma_busy: bool,
    state: ControllerState,
    caset: Option<(u16, u16)>,
    raset: Option<(u16, u16)>,
    cursor_x: u16,
    cursor_y: u16,
    written_bytes: usize,
    pending_hi: Option<u8>,
    trace: Vec<BusEvent>,
}

impl St7789Controller {
    fn new(gram_w: usize, gram_h: usize) -> Self {
        Self {
            gram_w,
            gram_h,
            gram: vec![Rgb565::BLACK; gram_w * gram_h],
            dc_high: false,
            dma_busy: false,
            state: ControllerState::Idle,
            caset: None,
            raset: None,
            cursor_x: 0,
            cursor_y: 0,
            written_bytes: 0,
            pending_hi: None,
            trace: Vec::new(),
        }
    }

    fn set_dc(&mut self, high: bool) {
        self.dc_high = high;
        self.trace.push(BusEvent::Dc(high));
    }

    fn process_write(&mut self, bytes: &[u8], is_dma: bool) -> Result<(), ProtocolError> {
        if is_dma {
            self.dma_busy = true;
            self.trace.push(BusEvent::DmaWrite(bytes.to_vec()));
        } else {
            if self.dma_busy {
                return Err(ProtocolError::BlockingWriteDuringDma);
            }
            self.trace.push(BusEvent::Write(bytes.to_vec()));
        }

        if !self.dc_high {
            for &cmd in bytes {
                match cmd {
                    0x2A => self.state = ControllerState::ExpectCaset,
                    0x2B => self.state = ControllerState::ExpectRaset,
                    0x2C => {
                        let (Some((xs, xe)), Some((ys, ye))) = (self.caset, self.raset) else {
                            return Err(ProtocolError::RamwrWithoutWindow);
                        };
                        self.state = ControllerState::WritingRam;
                        self.cursor_x = xs;
                        self.cursor_y = ys;
                        self.written_bytes = 0;
                        self.pending_hi = None;
                        let _ = (xe, ye);
                    }
                    _ => self.state = ControllerState::Idle,
                }
            }
            return Ok(());
        }

        match self.state {
            ControllerState::ExpectCaset => {
                if bytes.len() != 4 {
                    return Err(ProtocolError::InvalidWindowParamLen {
                        cmd: 0x2A,
                        len: bytes.len(),
                    });
                }
                let xs = u16::from_be_bytes([bytes[0], bytes[1]]);
                let xe = u16::from_be_bytes([bytes[2], bytes[3]]);
                if xs > xe {
                    return Err(ProtocolError::InvalidWindowRange {
                        cmd: 0x2A,
                        start: xs,
                        end: xe,
                    });
                }
                self.caset = Some((xs, xe));
                self.state = ControllerState::Idle;
                Ok(())
            }
            ControllerState::ExpectRaset => {
                if bytes.len() != 4 {
                    return Err(ProtocolError::InvalidWindowParamLen {
                        cmd: 0x2B,
                        len: bytes.len(),
                    });
                }
                let ys = u16::from_be_bytes([bytes[0], bytes[1]]);
                let ye = u16::from_be_bytes([bytes[2], bytes[3]]);
                if ys > ye {
                    return Err(ProtocolError::InvalidWindowRange {
                        cmd: 0x2B,
                        start: ys,
                        end: ye,
                    });
                }
                self.raset = Some((ys, ye));
                self.state = ControllerState::Idle;
                Ok(())
            }
            ControllerState::WritingRam => {
                let (Some((xs, xe)), Some((ys, ye))) = (self.caset, self.raset) else {
                    return Err(ProtocolError::RamwrWithoutWindow);
                };
                let capacity_bytes =
                    ((xe - xs + 1) as usize) * ((ye - ys + 1) as usize) * 2;
                let new_total = self.written_bytes + bytes.len();
                if new_total > capacity_bytes {
                    return Err(ProtocolError::WindowOverflow {
                        expected: capacity_bytes,
                        got: new_total,
                    });
                }
                for &b in bytes {
                    if let Some(hi) = self.pending_hi.take() {
                        let px = Rgb565(u16::from_be_bytes([hi, b]));
                        let gx = self.cursor_x as usize;
                        let gy = self.cursor_y as usize;
                        if gx < self.gram_w && gy < self.gram_h {
                            self.gram[gy * self.gram_w + gx] = px;
                        }
                        if self.cursor_x < xe {
                            self.cursor_x += 1;
                        } else {
                            self.cursor_x = xs;
                            self.cursor_y = self.cursor_y.saturating_add(1);
                        }
                    } else {
                        self.pending_hi = Some(b);
                    }
                }
                self.written_bytes = new_total;
                Ok(())
            }
            ControllerState::Idle => Err(ProtocolError::PixelWriteWithoutRamwr),
        }
    }

    fn wait_dma(&mut self) -> Result<(), ProtocolError> {
        self.dma_busy = false;
        self.trace.push(BusEvent::WaitDma);
        Ok(())
    }

    fn finish_frame_check(&self) -> Result<(), ProtocolError> {
        if self.pending_hi.is_some() {
            return Err(ProtocolError::OddPixelByteCount(self.written_bytes));
        }
        Ok(())
    }

    fn replay(gram_w: usize, gram_h: usize, trace: &[BusEvent]) -> Result<Self, ProtocolError> {
        let mut model = Self::new(gram_w, gram_h);
        for ev in trace {
            match ev {
                BusEvent::Dc(high) => model.set_dc(*high),
                BusEvent::Write(bytes) => model.process_write(bytes, false)?,
                BusEvent::DmaWrite(bytes) => model.process_write(bytes, true)?,
                BusEvent::WaitDma => model.wait_dma()?,
            }
        }
        model.finish_frame_check()?;
        Ok(model)
    }
}

#[derive(Clone)]
struct SharedController(Rc<RefCell<St7789Controller>>);

impl SharedController {
    fn new(gram_w: usize, gram_h: usize) -> Self {
        Self(Rc::new(RefCell::new(St7789Controller::new(gram_w, gram_h))))
    }

    fn dc_pin(&self) -> ModelDcPin {
        ModelDcPin(self.clone())
    }

    fn spi_bus(&self) -> ModelSpiBus {
        ModelSpiBus(self.clone())
    }
}

struct ModelDcPin(SharedController);

impl PinErrorType for ModelDcPin {
    type Error = Infallible;
}

impl OutputPin for ModelDcPin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.0.0.borrow_mut().set_dc(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.0.0.borrow_mut().set_dc(true);
        Ok(())
    }
}

struct ModelSpiBus(SharedController);

impl SpiErrorType for ModelSpiBus {
    type Error = Infallible;
}

impl SpiDevice<u8> for ModelSpiBus {
    fn transaction(&mut self, ops: &mut [SpiOp<'_, u8>]) -> Result<(), Self::Error> {
        let mut ctrl = self.0.0.borrow_mut();
        for op in ops {
            if let SpiOp::Write(buf) = op {
                ctrl.process_write(buf, false).expect("sync bus protocol error");
            }
        }
        Ok(())
    }
}

impl AsyncSpiDma for ModelSpiBus {
    type Error = Infallible;

    fn write_blocking(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        self.0
            .0
            .borrow_mut()
            .process_write(bytes, false)
            .expect("dma blocking write protocol error");
        Ok(())
    }

    fn start_dma_rgb565_be(&mut self, pixels: &[Rgb565]) -> Result<(), Self::Error> {
        let mut bytes = Vec::with_capacity(pixels.len() * 2);
        for px in pixels {
            bytes.extend_from_slice(&px.to_be_bytes());
        }
        self.0
            .0
            .borrow_mut()
            .process_write(&bytes, true)
            .expect("dma rgb565 write protocol error");
        Ok(())
    }

    fn start_dma_tx(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        self.0
            .0
            .borrow_mut()
            .process_write(bytes, true)
            .expect("dma tx write protocol error");
        Ok(())
    }

    fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
        self.0
            .0
            .borrow_mut()
            .wait_dma()
            .expect("dma wait protocol error");
        Ok(())
    }
}

fn pixel_pattern(x: i32, y: i32) -> Rgb565 {
    let r = ((x.max(0) * 31) / 319) as u16;
    let g = ((y.max(0) * 63) / 239) as u16;
    let b = (((x + y).max(0) * 31) / 558) as u16;
    Rgb565((r << 11) | (g << 5) | b)
}

#[test]
fn sync_and_dma_produce_identical_gram_for_single_pixel_clip_multistrip_and_offset() {
    let cfg = St7789Config {
        width: 40,
        height: 30,
        x_offset: 18,
        y_offset: 6,
        madctl: 0x60,
        invert_colors: true,
    };
    let gram_w = 64;
    let gram_h = 48;

    let sync_model = SharedController::new(gram_w, gram_h);
    let dma_model = SharedController::new(gram_w, gram_h);

    let mut sync_drv = St7789::without_rst(sync_model.spi_bus(), sync_model.dc_pin(), cfg);
    let mut dma_drv = St7789Dma::without_rst(dma_model.spi_bus(), dma_model.dc_pin(), cfg);

    // 1. Single pixel (1x1)
    let single_rect = IRect::new(5, 7, 1, 1);
    let single_px = [pixel_pattern(5, 7)];
    sync_drv.flush(single_rect, &single_px).unwrap();
    let mut dma_a = [Rgb565::BLACK; 64];
    let mut dma_b = [Rgb565::BLACK; 64];
    stream_strips_ping_pong(&mut dma_drv, single_rect, &mut dma_a, &mut dma_b, |stripe, out| {
        assert_eq!(stripe, single_rect);
        out.copy_from_slice(&single_px);
    })
    .unwrap();

    // 2. Clipped rect (partially out of bounds on left and bottom)
    let clip_rect = IRect::new(-3, 25, 10, 8);
    let mut clip_src = Vec::with_capacity((clip_rect.width() * clip_rect.height()) as usize);
    for y in clip_rect.y0..clip_rect.y1 {
        for x in clip_rect.x0..clip_rect.x1 {
            clip_src.push(pixel_pattern(x, y));
        }
    }
    sync_drv.flush(clip_rect, &clip_src).unwrap();
    stream_strips_ping_pong(&mut dma_drv, clip_rect, &mut dma_a, &mut dma_b, |stripe, out| {
        let mut idx = 0;
        for y in stripe.y0..stripe.y1 {
            for x in stripe.x0..stripe.x1 {
                out[idx] = pixel_pattern(x, y);
                idx += 1;
            }
        }
    })
    .unwrap();

    // 3. Multi-strip window (20x9 with 64-px buffer -> adaptive 3 rows/strip -> 3 strips)
    let multi_rect = IRect::new(10, 4, 20, 9);
    let mut sync_strip = [Rgb565::BLACK; 64];
    sync_drv
        .stream_window(multi_rect, &mut sync_strip, |stripe, out| {
            let mut idx = 0;
            for y in stripe.y0..stripe.y1 {
                for x in stripe.x0..stripe.x1 {
                    out[idx] = pixel_pattern(x, y);
                    idx += 1;
                }
            }
        })
        .unwrap();
    stream_strips_ping_pong(&mut dma_drv, multi_rect, &mut dma_a, &mut dma_b, |stripe, out| {
        let mut idx = 0;
        for y in stripe.y0..stripe.y1 {
            for x in stripe.x0..stripe.x1 {
                out[idx] = pixel_pattern(x, y);
                idx += 1;
            }
        }
    })
    .unwrap();

    let sync_ctrl = sync_model.0.borrow();
    let dma_ctrl = dma_model.0.borrow();
    sync_ctrl.finish_frame_check().unwrap();
    dma_ctrl.finish_frame_check().unwrap();

    assert_eq!(sync_ctrl.gram, dma_ctrl.gram, "sync and DMA GRAM must match pixel-for-pixel");

    // Verify offset placement directly in GRAM.
    let gx = (5 + cfg.x_offset as i32) as usize;
    let gy = (7 + cfg.y_offset as i32) as usize;
    assert_eq!(sync_ctrl.gram[gy * gram_w + gx], pixel_pattern(5, 7));

    // Verify trace replay produces the exact same GRAM.
    let replayed = St7789Controller::replay(gram_w, gram_h, &dma_ctrl.trace).unwrap();
    assert_eq!(replayed.gram, dma_ctrl.gram);
}

#[test]
fn bus_model_detects_wrong_command_order_and_byte_count_mismatches() {
    // RAMWR before CASET/RASET
    let mut m = St7789Controller::new(16, 16);
    m.set_dc(false);
    assert_eq!(
        m.process_write(&[0x2C], false),
        Err(ProtocolError::RamwrWithoutWindow)
    );

    // Invalid CASET parameter length
    let mut m = St7789Controller::new(16, 16);
    m.set_dc(false);
    m.process_write(&[0x2A], false).unwrap();
    m.set_dc(true);
    assert_eq!(
        m.process_write(&[0x00, 0x01, 0x00], false),
        Err(ProtocolError::InvalidWindowParamLen { cmd: 0x2A, len: 3 })
    );

    // Odd pixel byte count detected at frame check
    let mut m = St7789Controller::new(16, 16);
    m.set_dc(false);
    m.process_write(&[0x2A], false).unwrap();
    m.set_dc(true);
    m.process_write(&[0, 0, 0, 1], false).unwrap();
    m.set_dc(false);
    m.process_write(&[0x2B], false).unwrap();
    m.set_dc(true);
    m.process_write(&[0, 0, 0, 0], false).unwrap();
    m.set_dc(false);
    m.process_write(&[0x2C], false).unwrap();
    m.set_dc(true);
    m.process_write(&[0xAA, 0xBB, 0xCC], false).unwrap();
    assert_eq!(
        m.finish_frame_check(),
        Err(ProtocolError::OddPixelByteCount(3))
    );

    // Overflow beyond window capacity (2x1 = 4 bytes)
    let mut m = St7789Controller::new(16, 16);
    m.set_dc(false);
    m.process_write(&[0x2A], false).unwrap();
    m.set_dc(true);
    m.process_write(&[0, 0, 0, 1], false).unwrap();
    m.set_dc(false);
    m.process_write(&[0x2B], false).unwrap();
    m.set_dc(true);
    m.process_write(&[0, 0, 0, 0], false).unwrap();
    m.set_dc(false);
    m.process_write(&[0x2C], false).unwrap();
    m.set_dc(true);
    assert_eq!(
        m.process_write(&[0, 1, 2, 3, 4, 5], false),
        Err(ProtocolError::WindowOverflow {
            expected: 4,
            got: 6
        })
    );
}
