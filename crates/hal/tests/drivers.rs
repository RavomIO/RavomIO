//! Driver tests with mocked SPI/I2C/GPIO buses.

use core::convert::Infallible;

use ravomio_ui::{Color, DamageList, IRect, InputSource, MonoPageSink, PalEvent, Rgb565};

mod embedded_hal_tests {
    use super::*;
    use embedded_hal::delay::DelayNs;
    use embedded_hal::digital::{ErrorType as PinErr, InputPin, OutputPin};
    use embedded_hal::i2c::{ErrorType as I2cErr, I2c, Operation as I2cOp};
    use embedded_hal::spi::{ErrorType as SpiErr, Operation as SpiOp, SpiDevice};
    use ravomio_hal::{
        BitBangI2c, BitBangI2cError, GpioKeypad, NoPin, OledConfig, Ssd1306I2c, Ssd1306Spi, St7789,
        St7789Config,
    };
    use ravomio_ui::render_strips;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct NoopDelay;
    impl DelayNs for NoopDelay {
        fn delay_ns(&mut self, _: u32) {}
    }

    #[derive(Clone, Default)]
    struct SharedPinState {
        dc_high: Rc<RefCell<bool>>,
    }

    struct MockDcPin(SharedPinState);
    impl PinErr for MockDcPin {
        type Error = Infallible;
    }
    impl OutputPin for MockDcPin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            *self.0.dc_high.borrow_mut() = false;
            Ok(())
        }
        fn set_high(&mut self) -> Result<(), Self::Error> {
            *self.0.dc_high.borrow_mut() = true;
            Ok(())
        }
    }

    struct RecordingSpi {
        pin: SharedPinState,
        cmds: Vec<u8>,
        data_bytes: Vec<u8>,
    }

    impl SpiErr for RecordingSpi {
        type Error = Infallible;
    }

    impl SpiDevice<u8> for RecordingSpi {
        fn transaction(&mut self, ops: &mut [SpiOp<'_, u8>]) -> Result<(), Self::Error> {
            let is_data = *self.pin.dc_high.borrow();
            for op in ops {
                if let SpiOp::Write(buf) = op {
                    if is_data {
                        self.data_bytes.extend_from_slice(buf);
                    } else {
                        self.cmds.extend_from_slice(buf);
                    }
                }
            }
            Ok(())
        }
    }

    #[test]
    fn st7789_spi_driver_sets_caset_raset_with_offset_and_streams_be_rgb565() {
        let state = SharedPinState::default();
        let spi = RecordingSpi {
            pin: state.clone(),
            cmds: Vec::new(),
            data_bytes: Vec::new(),
        };
        let mut st = St7789::without_rst(spi, MockDcPin(state), St7789Config::catcat_284x240());
        st.init(&mut NoopDelay).unwrap();

        let (mut spi, dc, _) = st.into_parts();
        assert!(spi.cmds.contains(&0x11)); // SLPOUT
        assert!(spi.cmds.contains(&0x29)); // DISPON
        spi.cmds.clear();
        spi.data_bytes.clear();

        let mut st = St7789::without_rst(spi, dc, St7789Config::catcat_284x240());
        let mut strip = [Rgb565::BLACK; 64];
        let mut dmg = DamageList::<2>::new();
        // 1px * 4h dirty strip at x=10, y=20 (with x_offset=18 -> XS=28, XE=28, YS=20, YE=23)
        let rect = IRect::new(10, 20, 1, 4);
        dmg.push(rect);
        let stats = render_strips(&dmg, Color::WHITE, &mut strip, &mut st, |_c| {}).unwrap();
        assert_eq!(stats.bytes, 8);

        let (spi, _, _) = st.into_parts();
        assert_eq!(spi.cmds, vec![0x2A, 0x2B, 0x2C]);
        // CASET (4B) + RASET (4B) + 4 white pixels (8B = 0xFF * 8)
        assert_eq!(
            spi.data_bytes,
            vec![
                0, 28, 0, 28, // CASET: XS=28, XE=28
                0, 20, 0, 23, // RASET: YS=20, YE=23
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ]
        );
    }

    #[test]
    fn catcat_284x240_full_frame_offset_and_init_sequence() {
        let cfg = St7789Config::catcat_284x240();
        assert_eq!(cfg.width, 284);
        assert_eq!(cfg.height, 240);
        assert_eq!(cfg.x_offset, 18);
        assert_eq!(cfg.y_offset, 0);
        assert_eq!(cfg.madctl, 0x60);
        assert!(cfg.invert_colors);

        let state = SharedPinState::default();
        let spi = RecordingSpi {
            pin: state.clone(),
            cmds: Vec::new(),
            data_bytes: Vec::new(),
        };
        let mut st = St7789::without_rst(spi, MockDcPin(state), cfg);
        st.init(&mut NoopDelay).unwrap();

        let (mut spi, dc, _) = st.into_parts();
        for cmd in [0x11u8, 0x3A, 0x36, 0x21, 0x29] {
            assert!(spi.cmds.contains(&cmd), "missing ST7789 init cmd 0x{cmd:02X}");
        }
        spi.cmds.clear();
        spi.data_bytes.clear();

        let mut st = St7789::without_rst(spi, dc, cfg);
        let clipped = st.begin_window(IRect::new(-10, -10, 400, 400)).unwrap();
        assert_eq!(clipped, IRect::new(0, 0, 284, 240));
        let (spi, _, _) = st.into_parts();
        assert_eq!(spi.cmds, vec![0x2A, 0x2B, 0x2C]);
        // Full 284x240 with x_offset=18: XS=18 (0,18), XE=301 (1,45), YS=0 (0,0), YE=239 (0,239)
        assert_eq!(spi.data_bytes, vec![0, 18, 1, 45, 0, 0, 0, 239]);
    }

    #[test]
    fn st7789_begin_window_and_write_pixels_stream_small_and_large_bursts() {
        let state = SharedPinState::default();
        let spi = RecordingSpi {
            pin: state.clone(),
            cmds: Vec::new(),
            data_bytes: Vec::new(),
        };
        let mut st = St7789::without_rst(spi, MockDcPin(state.clone()), St7789Config::catcat_284x240());

        // Out-of-bounds window emits no commands and returns empty rect.
        let empty = st.begin_window(IRect::new(300, 0, 10, 10)).unwrap();
        assert!(empty.is_empty());

        // Partially out-of-bounds window clips cleanly and sets DC high after RAMWR.
        let clipped = st.begin_window(IRect::new(-2, 10, 10, 50)).unwrap();
        assert_eq!(clipped, IRect::new(0, 10, 8, 50));
        assert!(*state.dc_high.borrow());

        // Empty slice is a no-op; small (<= 32 px) and large (> 32 px) bursts stream big-endian.
        st.write_pixels(&[]).unwrap();
        let small: Vec<Rgb565> = (0..16).map(|i| Rgb565(0x1000 + i)).collect();
        let large: Vec<Rgb565> = (0..384).map(|i| Rgb565(0x2000 + i)).collect();
        st.write_pixels(&small).unwrap();
        st.write_pixels(&large).unwrap();

        let (spi, _, _) = st.into_parts();
        assert_eq!(spi.cmds, vec![0x2A, 0x2B, 0x2C]);
        let mut expected = vec![
            0, 18, 0, 25, // CASET: x_offset=18, 0..=7 -> 18..=25
            0, 10, 0, 59, // RASET: 10..=59
        ];
        for px in small.iter().chain(large.iter()) {
            expected.extend_from_slice(&px.to_be_bytes());
        }
        assert_eq!(spi.data_bytes, expected);
    }

    #[test]
    fn st7789_stream_window_sends_single_header_across_multiple_strips() {
        let state = SharedPinState::default();
        let spi = RecordingSpi {
            pin: state.clone(),
            cmds: Vec::new(),
            data_bytes: Vec::new(),
        };
        let mut st = St7789::without_rst(spi, MockDcPin(state), St7789Config::catcat_284x240());

        // 10x7 window with a 25-pixel strip buffer -> adaptive_chunk_rows(25, 10, 7) = 2 -> 4 strips (2, 2, 2, 1)
        let mut strip_buf = [Rgb565::BLACK; 25];
        let stats = st
            .stream_window(IRect::new(5, 10, 10, 7), &mut strip_buf, |stripe, out| {
                for (i, px) in out.iter_mut().enumerate() {
                    *px = Rgb565(((stripe.y0 as u16) << 4) | (i as u16));
                }
            })
            .unwrap();

        assert_eq!(stats.clipped, IRect::new(5, 10, 10, 7));
        assert_eq!(stats.strips, 4);
        assert_eq!(stats.pixels, 70);

        let (spi, _, _) = st.into_parts();
        // CASET + RASET + RAMWR sent ONCE for all 4 strips!
        assert_eq!(spi.cmds, vec![0x2A, 0x2B, 0x2C]);
        assert_eq!(spi.data_bytes.len(), 8 + 70 * 2);
    }

    struct RecordingI2c {
        packets: Vec<(u8, Vec<u8>)>,
    }

    impl I2cErr for RecordingI2c {
        type Error = Infallible;
    }

    impl I2c for RecordingI2c {
        fn transaction(&mut self, addr: u8, ops: &mut [I2cOp<'_>]) -> Result<(), Self::Error> {
            for op in ops {
                if let I2cOp::Write(b) = op {
                    self.packets.push((addr, b.to_vec()));
                }
            }
            Ok(())
        }
    }

    #[test]
    fn ssd1306_and_sh1106_i2c_spi_drivers_apply_charge_pump_and_column_offset() {
        let mut sh = Ssd1306I2c::new(
            RecordingI2c {
                packets: Vec::new(),
            },
            OledConfig::sh1106_128x64(),
        );
        sh.init().unwrap();
        sh.flush_page(3, 10, &[0xAA, 0x55]).unwrap();

        let bus = sh.into_inner();
        // Init packet must contain SH1106/CH1116 DC-DC pump command 0xAD, 0x8B
        assert!(bus.packets[0].1.windows(2).any(|w| w == [0xAD, 0x8B]));
        // Address packet for page 3, x0 = 10 + col_offset(2) = 12 (0x0C -> lo=0x0C, hi=0x10)
        assert_eq!(bus.packets[1], (0x3C, vec![0x00, 0xB3, 0x0C, 0x10]));
        assert_eq!(bus.packets[2], (0x3C, vec![0x40, 0xAA, 0x55]));

        // Also test 4-wire SPI SSD1306 variant (`0x8D, 0x14` charge pump, `col_offset = 0`)
        let pstate = SharedPinState::default();
        let mut spi_oled = Ssd1306Spi::without_rst(
            RecordingSpi {
                pin: pstate.clone(),
                cmds: Vec::new(),
                data_bytes: Vec::new(),
            },
            MockDcPin(pstate),
            OledConfig::ssd1306_128x64(),
        );
        spi_oled.init(&mut NoopDelay).unwrap();
        spi_oled.flush_page(1, 5, &[0xF0]).unwrap();
        let (spi_rec, _, _) = spi_oled.into_parts();
        assert!(spi_rec.cmds.windows(2).any(|w| w == [0x8D, 0x14]));
        assert_eq!(&spi_rec.cmds[spi_rec.cmds.len() - 3..], &[0xB1, 0x05, 0x10]);
        assert_eq!(spi_rec.data_bytes, vec![0xF0]);
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct OledI2cMetrics {
        tx_count: usize,
        cmd_tx_count: usize,
        data_tx_count: usize,
        payload_bytes: usize,
        overhead_bytes: usize,
        max_tx_len: usize,
        last_page: Option<u8>,
        last_hw_col: Option<u8>,
    }

    fn decode_oled_i2c_stream(
        packets: &[(u8, Vec<u8>)],
        expected_addr: u8,
        pages: usize,
        gram_cols: usize,
    ) -> (Vec<Vec<u8>>, OledI2cMetrics) {
        let mut gram = vec![vec![0u8; gram_cols]; pages];
        let mut cur_page: Option<usize> = None;
        let mut cur_col: usize = 0;
        let mut metrics = OledI2cMetrics::default();

        for (addr, pkt) in packets {
            assert_eq!(*addr, expected_addr, "unexpected I2C address");
            assert!(!pkt.is_empty(), "empty I2C packet");
            metrics.tx_count += 1;
            metrics.max_tx_len = metrics.max_tx_len.max(pkt.len());
            match pkt[0] {
                0x00 => {
                    metrics.cmd_tx_count += 1;
                    metrics.overhead_bytes += pkt.len();
                    if pkt.len() == 4
                        && (pkt[1] & 0xF0) == 0xB0
                        && (pkt[2] & 0xF0) == 0x00
                        && (pkt[3] & 0xF0) == 0x10
                    {
                        let page = (pkt[1] & 0x0F) as usize;
                        let col = ((pkt[3] & 0x0F) << 4) | (pkt[2] & 0x0F);
                        cur_page = Some(page);
                        cur_col = col as usize;
                        metrics.last_page = Some(page as u8);
                        metrics.last_hw_col = Some(col);
                    }
                }
                0x40 => {
                    let page = cur_page.expect("data packet before page/column address");
                    let data = &pkt[1..];
                    metrics.data_tx_count += 1;
                    metrics.payload_bytes += data.len();
                    metrics.overhead_bytes += 1; // 0x40 control byte
                    for &b in data {
                        gram[page][cur_col] = b;
                        cur_col += 1;
                    }
                }
                other => panic!("unexpected OLED I2C control byte: {other:#04x}"),
            }
        }

        (gram, metrics)
    }

    #[test]
    fn oled_i2c_packet_budget_and_page_addressing_across_configs_and_edges() {
        let configs = [
            (OledConfig::ssd1306_128x32(), 4usize, 128usize),
            (OledConfig::ssd1306_128x64(), 8usize, 128usize),
            (OledConfig::sh1106_128x64(), 8usize, 132usize),
        ];
        let budgets = [17usize, 33, 65, 129]; // 16, 32, 64, 128 data bytes + 1 control byte

        for (cfg, pages, gram_cols) in configs {
            let full_row: Vec<u8> = (0u8..128).map(|i| i.wrapping_mul(3) ^ 0x5A).collect();
            for &budget in &budgets {
                let mut drv = Ssd1306I2c::new(
                    RecordingI2c {
                        packets: Vec::new(),
                    },
                    cfg,
                )
                .with_max_i2c_write(budget);
                assert_eq!(drv.max_data_chunk(), budget - 1);

                for p in 0..pages as u8 {
                    drv.flush_page(p, 0, &full_row).unwrap();
                }
                // Out-of-bounds page and empty payload are no-ops.
                drv.flush_page(pages as u8, 0, &full_row).unwrap();
                drv.flush_page(0, 0, &[]).unwrap();

                let bus = drv.into_inner();
                let (gram, metrics) =
                    decode_oled_i2c_stream(&bus.packets, cfg.i2c_addr, pages, gram_cols);

                assert!(
                    metrics.max_tx_len <= budget,
                    "tx {} exceeded budget {budget}",
                    metrics.max_tx_len
                );
                let expected_data_tx_per_page = full_row.len().div_ceil(budget - 1);
                assert_eq!(metrics.cmd_tx_count, pages);
                assert_eq!(metrics.data_tx_count, pages * expected_data_tx_per_page);
                assert_eq!(metrics.payload_bytes, pages * 128);
                assert_eq!(
                    metrics.overhead_bytes,
                    pages * 4 + pages * expected_data_tx_per_page
                );

                let off = cfg.column_offset as usize;
                for row in &gram {
                    assert_eq!(&row[off..off + 128], full_row.as_slice());
                }
            }

            // Edge columns & short tail packet clipping under a 17-byte (16B data) budget.
            let mut drv = Ssd1306I2c::new(
                RecordingI2c {
                    packets: Vec::new(),
                },
                cfg,
            )
            .with_max_i2c_write(17);
            let tail_data: Vec<u8> = (0u8..50).map(|i| 0xA0u8.wrapping_add(i)).collect();
            drv.flush_page(0, -2, &[0x11, 0x22, 0x33, 0x44]).unwrap(); // clips to x=0, [0x33, 0x44]
            drv.flush_page(1, 126, &[0x77, 0x88, 0x99, 0xAA]).unwrap(); // clips to x=126, [0x77, 0x88]
            drv.flush_page(2, 10, &tail_data).unwrap(); // 16 + 16 + 16 + 2 short tail

            let bus = drv.into_inner();
            let (gram, metrics) =
                decode_oled_i2c_stream(&bus.packets, cfg.i2c_addr, pages, gram_cols);
            assert!(metrics.max_tx_len <= 17);
            assert_eq!(metrics.cmd_tx_count, 3);
            assert_eq!(metrics.data_tx_count, 1 + 1 + 4);
            assert_eq!(metrics.payload_bytes, 2 + 2 + 50);
            assert_eq!(metrics.overhead_bytes, 3 * 4 + 6);
            assert_eq!(metrics.last_page, Some(2));
            assert_eq!(metrics.last_hw_col, Some(10 + cfg.column_offset));

            let off = cfg.column_offset as usize;
            assert_eq!(&gram[0][off..off + 2], &[0x33, 0x44]);
            assert_eq!(&gram[1][off + 126..off + 128], &[0x77, 0x88]);
            assert_eq!(&gram[2][off + 10..off + 60], tail_data.as_slice());
        }
    }

    struct ToggleInputPin(bool);
    impl PinErr for ToggleInputPin {
        type Error = Infallible;
    }
    impl InputPin for ToggleInputPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            Ok(self.0)
        }
        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(!self.0)
        }
    }

    #[test]
    fn gpio_keypad_emits_rising_edge_events_without_duplicate_holds() {
        let mut kp = GpioKeypad::new_active_low(
            ToggleInputPin(false), // NEXT pressed (active-low = false)
            NoPin,
            ToggleInputPin(false), // CONFIRM pressed simultaneously
        );
        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::FocusNext));
        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::Confirm));
        // Still held low on next poll -> no duplicate repeat!
        assert_eq!(kp.poll_event().unwrap(), None);
    }

    struct OpenDrainPin {
        drive_high: bool,
        force_low_on_ack: bool,
        clocks: Rc<RefCell<u32>>,
        is_scl: bool,
    }

    impl PinErr for OpenDrainPin {
        type Error = Infallible;
    }

    impl OutputPin for OpenDrainPin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            self.drive_high = false;
            Ok(())
        }
        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.drive_high = true;
            if self.is_scl {
                *self.clocks.borrow_mut() += 1;
            }
            Ok(())
        }
    }

    impl InputPin for OpenDrainPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            if !self.is_scl && self.drive_high && self.force_low_on_ack {
                Ok(false) // Slave pulls SDA low (ACK)
            } else {
                Ok(self.drive_high)
            }
        }
        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(!self.is_high()?)
        }
    }

    #[test]
    fn bitbang_i2c_handles_ack_and_nack_correctly() {
        let clocks = Rc::new(RefCell::new(0));
        let scl = OpenDrainPin {
            drive_high: true,
            force_low_on_ack: false,
            clocks: clocks.clone(),
            is_scl: true,
        };
        let sda_ack = OpenDrainPin {
            drive_high: true,
            force_low_on_ack: true,
            clocks: clocks.clone(),
            is_scl: false,
        };
        let mut i2c_ok = BitBangI2c::fast_mode_400khz(scl, sda_ack, NoopDelay);
        assert_eq!(i2c_ok.write(0x3C, &[0x00, 0xAF]), Ok(()));

        // Now test NACK when no slave pulls SDA low
        let clocks2 = Rc::new(RefCell::new(0));
        let scl2 = OpenDrainPin {
            drive_high: true,
            force_low_on_ack: false,
            clocks: clocks2.clone(),
            is_scl: true,
        };
        let sda_nack = OpenDrainPin {
            drive_high: true,
            force_low_on_ack: false,
            clocks: clocks2,
            is_scl: false,
        };
        let mut i2c_nack = BitBangI2c::fast_mode_400khz(scl2, sda_nack, NoopDelay);
        assert_eq!(i2c_nack.write(0x3C, &[]), Err(BitBangI2cError::NackAddress));
    }
}

mod dma {
    use ravomio_ui::{
        Canvas, Color, DamageList, IRect, Rgb565, Theme, render_strips_dma_ping_pong,
    };
    #[test]
    fn st7789_dma_driver_streams_nonblocking_rgb565_bursts() {
        use ravomio_hal::{AsyncSpiDma, NoPin, St7789Config, St7789Dma};

        #[derive(Default)]
        struct MockSpiDma {
            cmds: Vec<Vec<u8>>,
            dma_pixels: usize,
            busy: bool,
            waits: usize,
        }

        impl AsyncSpiDma for MockSpiDma {
            type Error = core::convert::Infallible;
            fn write_blocking(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
                assert!(!self.busy, "command issued before previous DMA finished");
                self.cmds.push(bytes.to_vec());
                Ok(())
            }
            fn start_dma_rgb565_be(&mut self, pixels: &[Rgb565]) -> Result<(), Self::Error> {
                assert!(!self.busy);
                self.busy = true;
                self.dma_pixels += pixels.len();
                Ok(())
            }
            fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
                self.busy = false;
                self.waits += 1;
                Ok(())
            }
        }

        let mut drv = St7789Dma::new(
            MockSpiDma::default(),
            NoPin,
            NoPin,
            St7789Config::catcat_284x240(),
        );
        let mut dmg = DamageList::<2>::with_bounds(drv.bounds());
        dmg.push(IRect::new(0, 0, 284, 8));
        let mut a = [Rgb565(0x1234); 284 * 4];
        let mut b = [Rgb565(0x5678); 284 * 4];

        let stats =
            render_strips_dma_ping_pong(&dmg, Color::BLACK, &mut a, &mut b, &mut drv, |c| {
                c.fill_rect(IRect::new(0, 0, 284, 8), Theme::DARK.accent)
            })
            .unwrap();

        assert_eq!(stats.frame.flushes, 2);
        assert_eq!(stats.dma_overlapped_strips, 1);
        assert_eq!(drv.bus_mut().dma_pixels, 284 * 8);
        assert!(!drv.bus_mut().busy);
    }

    #[test]
    fn st7789_dma_single_window_multi_strip_streams_header_once_and_dispatches_fifo_vs_dma() {
        use core::convert::Infallible;
        use embedded_hal::digital::{ErrorType as PinErr, OutputPin};
        use ravomio_hal::{
            AsyncSpiDma, DMA_MIN_BYTES, DmaDispatch, St7789Config, St7789Dma, encode_rgb565_be,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        #[derive(Clone, Default)]
        struct DcState(Rc<RefCell<bool>>);

        struct TrackedDc(DcState);
        impl PinErr for TrackedDc {
            type Error = Infallible;
        }
        impl OutputPin for TrackedDc {
            fn set_low(&mut self) -> Result<(), Self::Error> {
                *self.0.0.borrow_mut() = false;
                Ok(())
            }
            fn set_high(&mut self) -> Result<(), Self::Error> {
                *self.0.0.borrow_mut() = true;
                Ok(())
            }
        }

        struct DetailedSpiDma {
            dc: DcState,
            cmds: Vec<u8>,
            wire_data: Vec<u8>,
            direct_data_writes: usize,
            dma_tx_transfers: usize,
            dma_rgb565_transfers: usize,
            busy: bool,
            waits: usize,
        }

        impl DetailedSpiDma {
            fn new(dc: DcState) -> Self {
                Self {
                    dc,
                    cmds: Vec::new(),
                    wire_data: Vec::new(),
                    direct_data_writes: 0,
                    dma_tx_transfers: 0,
                    dma_rgb565_transfers: 0,
                    busy: false,
                    waits: 0,
                }
            }
        }

        impl AsyncSpiDma for DetailedSpiDma {
            type Error = Infallible;

            fn write_blocking(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
                assert!(!self.busy, "blocking write while DMA in flight");
                if *self.dc.0.borrow() {
                    self.direct_data_writes += 1;
                    self.wire_data.extend_from_slice(bytes);
                } else {
                    self.cmds.extend_from_slice(bytes);
                }
                Ok(())
            }

            fn start_dma_rgb565_be(&mut self, pixels: &[Rgb565]) -> Result<(), Self::Error> {
                assert!(!self.busy, "DMA started while previous DMA in flight");
                assert!(*self.dc.0.borrow(), "DC must stay HIGH during pixel DMA");
                self.busy = true;
                self.dma_rgb565_transfers += 1;
                for px in pixels {
                    self.wire_data.extend_from_slice(&px.to_be_bytes());
                }
                Ok(())
            }

            fn start_dma_tx(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
                assert!(!self.busy, "DMA TX started while previous DMA in flight");
                assert!(*self.dc.0.borrow(), "DC must stay HIGH during byte DMA");
                self.busy = true;
                self.dma_tx_transfers += 1;
                self.wire_data.extend_from_slice(bytes);
                Ok(())
            }

            fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
                self.busy = false;
                self.waits += 1;
                Ok(())
            }
        }

        let dc = DcState::default();
        let mut drv = St7789Dma::without_rst(
            DetailedSpiDma::new(dc.clone()),
            TrackedDc(dc.clone()),
            St7789Config::catcat_284x240(),
        );

        // Out-of-bounds window emits nothing.
        assert!(
            drv.begin_window(IRect::new(284, 0, 10, 10))
                .unwrap()
                .is_empty()
        );
        assert!(drv.bus_mut().cmds.is_empty());

        // Open ONE window (clipped x=-2..6 -> 0..6, y=10..20) and send N strips of varying sizes.
        let clipped = drv.begin_window(IRect::new(-2, 10, 8, 10)).unwrap();
        assert_eq!(clipped, IRect::new(0, 10, 6, 10));
        assert!(*dc.0.borrow(), "begin_window must leave DC HIGH");
        // CASET (4B) + RASET (4B) used 2 blocking data writes.
        let header_data_writes = drv.bus_mut().direct_data_writes;
        assert_eq!(header_data_writes, 2);
        assert_eq!(drv.bus_mut().cmds, vec![0x2A, 0x2B, 0x2C]);

        let mut dma_buf = [0u8; 1024];

        // 0 px -> Empty no-op
        assert_eq!(
            drv.write_dma_strip(&[], &mut dma_buf).unwrap(),
            DmaDispatch::Empty
        );
        assert_eq!(drv.bus_mut().direct_data_writes, header_data_writes);
        assert_eq!(drv.bus_mut().dma_tx_transfers, 0);

        // Exact small-packet upper bound: 32 px = 64 B (< DMA_MIN_BYTES = 65) -> DirectFifo
        let strip_32: Vec<Rgb565> = (0..32).map(|i| Rgb565(0x1100 + i)).collect();
        assert_eq!(
            drv.write_dma_strip(&strip_32, &mut dma_buf).unwrap(),
            DmaDispatch::DirectFifo
        );
        assert!(!drv.bus_mut().busy);
        assert_eq!(drv.bus_mut().direct_data_writes, header_data_writes + 1);
        assert_eq!(drv.bus_mut().dma_tx_transfers, 0);

        // Exact large-packet lower bound: 33 px = 66 B (>= DMA_MIN_BYTES = 65) -> AsyncDma
        let strip_33: Vec<Rgb565> = (0..33).map(|i| Rgb565(0x2200 + i)).collect();
        assert_eq!(
            drv.write_dma_strip(&strip_33, &mut dma_buf).unwrap(),
            DmaDispatch::AsyncDma
        );
        assert!(drv.bus_mut().busy);
        assert_eq!(drv.bus_mut().dma_tx_transfers, 1);
        drv.wait_dma_idle().unwrap();

        // Large burst (> 256 px): 300 px = 600 B -> AsyncDma
        let strip_300: Vec<Rgb565> = (0..300).map(|i| Rgb565(0x3300 + i)).collect();
        assert_eq!(
            drv.write_dma_strip(&strip_300, &mut dma_buf).unwrap(),
            DmaDispatch::AsyncDma
        );
        assert!(drv.bus_mut().busy);
        assert_eq!(drv.bus_mut().dma_tx_transfers, 2);
        drv.wait_dma_idle().unwrap();

        // Raw byte boundary check: 64 B -> DirectFifo, 65 B (DMA_MIN_BYTES) -> AsyncDma
        let mut raw_64 = [0u8; 64];
        encode_rgb565_be(&strip_32, &mut raw_64);
        assert_eq!(
            drv.write_dma_bytes(&raw_64).unwrap(),
            DmaDispatch::DirectFifo
        );
        assert_eq!(drv.bus_mut().direct_data_writes, header_data_writes + 2);
        assert_eq!(drv.bus_mut().dma_tx_transfers, 2);

        let raw_65 = [0xABu8; DMA_MIN_BYTES];
        assert_eq!(drv.write_dma_bytes(&raw_65).unwrap(), DmaDispatch::AsyncDma);
        assert_eq!(drv.bus_mut().dma_tx_transfers, 3);
        drv.wait_dma_idle().unwrap();

        // Oversized strip relative to small dma_buf (100 px into 80 B = 40 px dma_buf):
        // chunks into 40 px (DMA + wait), 40 px (DMA + wait), 20 px (DirectFifo).
        let strip_100: Vec<Rgb565> = (0..100).map(|i| Rgb565(0x4400 + i)).collect();
        let mut small_dma_buf = [0u8; 80];
        assert_eq!(
            drv.write_dma_strip(&strip_100, &mut small_dma_buf).unwrap(),
            DmaDispatch::DirectFifo
        );
        assert!(!drv.bus_mut().busy);
        assert_eq!(drv.bus_mut().dma_tx_transfers, 5);
        assert_eq!(drv.bus_mut().direct_data_writes, header_data_writes + 3);

        // Verify CASET + RASET + RAMWR were emitted ONLY ONCE across all strips!
        assert_eq!(drv.bus_mut().cmds, vec![0x2A, 0x2B, 0x2C]);

        // Verify exact contiguous big-endian wire payload (CASET + RASET + all bursts in order).
        let mut expected = vec![
            0, 18, 0, 23, // CASET: x_offset=18, 0..=5 -> 18..=23
            0, 10, 0, 19, // RASET: 10..=19
        ];
        for px in strip_32
            .iter()
            .chain(strip_33.iter())
            .chain(strip_300.iter())
        {
            expected.extend_from_slice(&px.to_be_bytes());
        }
        expected.extend_from_slice(&raw_64);
        expected.extend_from_slice(&raw_65);
        for px in &strip_100 {
            expected.extend_from_slice(&px.to_be_bytes());
        }
        assert_eq!(drv.bus_mut().wire_data, expected);
    }

    #[test]
    fn st7789_dma_stream_window_ping_pong_and_damage_send_single_window_header() {
        use core::convert::Infallible;
        use embedded_hal::digital::{ErrorType as PinErr, OutputPin};
        use ravomio_hal::{
            AsyncSpiDma, St7789Config, St7789Dma, stream_damage_ping_pong,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        #[derive(Clone, Default)]
        struct DcState(Rc<RefCell<bool>>);
        struct TrackedDc(DcState);
        impl PinErr for TrackedDc {
            type Error = Infallible;
        }
        impl OutputPin for TrackedDc {
            fn set_low(&mut self) -> Result<(), Self::Error> {
                *self.0.0.borrow_mut() = false;
                Ok(())
            }
            fn set_high(&mut self) -> Result<(), Self::Error> {
                *self.0.0.borrow_mut() = true;
                Ok(())
            }
        }

        struct RecordingDma {
            dc: DcState,
            cmds: Vec<u8>,
            wire_data: Vec<u8>,
            fifo_pixel_writes: usize,
            dma_tx_writes: usize,
            dma_rgb565_writes: usize,
            busy: bool,
        }

        impl RecordingDma {
            fn new(dc: DcState) -> Self {
                Self {
                    dc,
                    cmds: Vec::new(),
                    wire_data: Vec::new(),
                    fifo_pixel_writes: 0,
                    dma_tx_writes: 0,
                    dma_rgb565_writes: 0,
                    busy: false,
                }
            }
        }

        impl AsyncSpiDma for RecordingDma {
            type Error = Infallible;
            fn write_blocking(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
                assert!(!self.busy);
                if *self.dc.0.borrow() {
                    self.wire_data.extend_from_slice(bytes);
                    // Header params are 4 bytes; count pixel FIFO bursts separately after RAMWR.
                    if self.cmds.last() == Some(&0x2C) {
                        self.fifo_pixel_writes += 1;
                    }
                } else {
                    self.cmds.extend_from_slice(bytes);
                }
                Ok(())
            }
            fn start_dma_rgb565_be(&mut self, pixels: &[Rgb565]) -> Result<(), Self::Error> {
                assert!(!self.busy);
                assert!(*self.dc.0.borrow());
                self.busy = true;
                self.dma_rgb565_writes += 1;
                for px in pixels {
                    self.wire_data.extend_from_slice(&px.to_be_bytes());
                }
                Ok(())
            }
            fn start_dma_tx(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
                assert!(!self.busy);
                assert!(*self.dc.0.borrow());
                self.busy = true;
                self.dma_tx_writes += 1;
                self.wire_data.extend_from_slice(bytes);
                Ok(())
            }
            fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
                self.busy = false;
                Ok(())
            }
        }

        // 1) Byte-buffer ping-pong over a 284x30 window with 284x12 (3408 px) DMA buffers:
        // 3 strips (12, 12, 6 rows) all >= 65 B, ONLY ONE CASET+RASET+RAMWR!
        let dc = DcState::default();
        let mut drv = St7789Dma::without_rst(
            RecordingDma::new(dc.clone()),
            TrackedDc(dc),
            St7789Config::catcat_284x240(),
        );
        let mut pixel_buf = vec![Rgb565::BLACK; 284 * 12];
        let mut dma_a = vec![0u8; 284 * 12 * 2];
        let mut dma_b = vec![0u8; 284 * 12 * 2];
        let stats = drv
            .stream_window_bytes_ping_pong(
                IRect::new(0, 0, 284, 30),
                &mut pixel_buf,
                &mut dma_a,
                &mut dma_b,
                |stripe, out| {
                    for (i, px) in out.iter_mut().enumerate() {
                        *px = Rgb565(((stripe.y0 as u16) << 8) ^ (i as u16));
                    }
                },
            )
            .unwrap();

        assert_eq!(stats.clipped, IRect::new(0, 0, 284, 30));
        assert_eq!(stats.strips, 3);
        assert_eq!(stats.dma_strips, 3);
        assert_eq!(stats.direct_fifo_strips, 0);
        assert_eq!(stats.overlapped_strips, 2);
        assert_eq!(stats.pixels, 284 * 30);
        assert_eq!(drv.bus_mut().cmds, vec![0x2A, 0x2B, 0x2C]);
        assert_eq!(drv.bus_mut().dma_tx_writes, 3);
        assert_eq!(drv.bus_mut().fifo_pixel_writes, 0);
        assert!(!drv.bus_mut().busy);
        // 8 header bytes (CASET+RASET) + 284*30*2 pixel bytes
        assert_eq!(drv.bus_mut().wire_data.len(), 8 + 284 * 30 * 2);

        // 2) Narrow 47x42 key dock fits in 1 single burst inside the 3408-px buffer!
        drv.bus_mut().cmds.clear();
        drv.bus_mut().wire_data.clear();
        drv.bus_mut().dma_tx_writes = 0;
        let dock_stats = drv
            .stream_window_bytes_ping_pong(
                IRect::new(12, 180, 47, 42),
                &mut pixel_buf,
                &mut dma_a,
                &mut dma_b,
                |_stripe, out| out.fill(Rgb565(0xF800)),
            )
            .unwrap();
        assert_eq!(dock_stats.strips, 1);
        assert_eq!(dock_stats.dma_strips, 1);
        assert_eq!(dock_stats.overlapped_strips, 0);
        assert_eq!(drv.bus_mut().cmds, vec![0x2A, 0x2B, 0x2C]);
        assert_eq!(drv.bus_mut().dma_tx_writes, 1);

        // 3) Tiny 8x3 chord (24 px = 48 B < DMA_MIN_BYTES) routes to FIFO with 0 DMA setups!
        drv.bus_mut().cmds.clear();
        drv.bus_mut().wire_data.clear();
        drv.bus_mut().dma_tx_writes = 0;
        drv.bus_mut().fifo_pixel_writes = 0;
        let tiny_stats = drv
            .stream_window_bytes_ping_pong(
                IRect::new(4, 4, 8, 3),
                &mut pixel_buf,
                &mut dma_a,
                &mut dma_b,
                |_stripe, out| out.fill(Rgb565(0x07E0)),
            )
            .unwrap();
        assert_eq!(tiny_stats.strips, 1);
        assert_eq!(tiny_stats.direct_fifo_strips, 1);
        assert_eq!(tiny_stats.dma_strips, 0);
        assert_eq!(drv.bus_mut().cmds, vec![0x2A, 0x2B, 0x2C]);
        assert_eq!(drv.bus_mut().fifo_pixel_writes, 1);
        assert_eq!(drv.bus_mut().dma_tx_writes, 0);

        // 4) StreamingDisplaySink via `stream_damage_ping_pong` sends 1 header per dirty rect
        // across multi-strip frames (2 strips of 40x2 + 1 small tail strip of 40x1? Use 20x5 with 40-px buf -> 20x2 DMA + 20x2 DMA + 20x1 FIFO!).
        drv.bus_mut().cmds.clear();
        drv.bus_mut().wire_data.clear();
        drv.bus_mut().dma_rgb565_writes = 0;
        drv.bus_mut().fifo_pixel_writes = 0;
        let mut dmg = DamageList::<2>::with_bounds(drv.bounds());
        dmg.push(IRect::new(0, 0, 20, 5));
        let mut buf_a = [Rgb565::BLACK; 40];
        let mut buf_b = [Rgb565::BLACK; 40];
        let dmg_stats = stream_damage_ping_pong(
            &mut drv,
            &dmg,
            Color::WHITE,
            &mut buf_a,
            &mut buf_b,
            |c| c.fill_rect(IRect::new(0, 0, 20, 5), Theme::DARK.accent),
        )
        .unwrap();
        // 20x2 (40 px = 80 B -> DMA), 20x2 (40 px = 80 B -> DMA), 20x1 (20 px = 40 B -> FIFO)
        assert_eq!(dmg_stats.strips, 3);
        assert_eq!(dmg_stats.dma_strips, 2);
        assert_eq!(dmg_stats.direct_fifo_strips, 1);
        assert_eq!(dmg_stats.overlapped_strips, 2);
        assert_eq!(dmg_stats.pixels, 100);
        assert_eq!(drv.bus_mut().cmds, vec![0x2A, 0x2B, 0x2C]);
        assert_eq!(drv.bus_mut().dma_rgb565_writes, 2);
        assert_eq!(drv.bus_mut().fifo_pixel_writes, 1);
        assert!(!drv.bus_mut().busy);
    }

    #[test]
    fn adaptive_chunk_rows_and_rgb565_packers_cover_all_edge_cases() {
        use ravomio_hal::{
            St7789Config, adaptive_chunk_rows, encode_rgb565_be, swap_rgb565_be_in_place,
        };

        // 47x42 key dock inside 3408-px (284x12) buffer fits in 1 single burst (42 rows).
        assert_eq!(adaptive_chunk_rows(3408, 47, 42), 42);
        // 284x240 full screen inside 3408-px buffer chunks into 12-row strips (20 exact strips).
        assert_eq!(adaptive_chunk_rows(3408, 284, 240), 12);
        // Width exceeding buffer pixel capacity clamps to 1 row.
        assert_eq!(adaptive_chunk_rows(100, 284, 240), 1);
        assert_eq!(adaptive_chunk_rows(1, 284, 5), 1);
        // Zero dimensions / zero buffer safely return 0.
        assert_eq!(adaptive_chunk_rows(0, 47, 42), 0);
        assert_eq!(adaptive_chunk_rows(3408, 0, 42), 0);
        assert_eq!(adaptive_chunk_rows(3408, 47, 0), 0);

        // St7789Config::chunk_rows clips to panel bounds.
        let cfg = St7789Config::catcat_284x240();
        assert_eq!(cfg.chunk_rows(3408, IRect::new(10, 10, 47, 42)), 42);
        assert_eq!(cfg.chunk_rows(3408, IRect::new(0, 0, 284, 240)), 12);
        assert_eq!(cfg.chunk_rows(3408, IRect::new(284, 0, 10, 10)), 0);

        // Big-endian RGB565 encode + in-place swap round-trip.
        let mut pixels = [Rgb565(0x1234), Rgb565(0xABCD), Rgb565(0x00FF)];
        let mut bytes = [0u8; 6];
        assert_eq!(encode_rgb565_be(&pixels, &mut bytes), 6);
        assert_eq!(bytes, [0x12, 0x34, 0xAB, 0xCD, 0x00, 0xFF]);

        // Odd/short output buffer truncates cleanly to whole pixels.
        let mut short = [0u8; 5];
        assert_eq!(encode_rgb565_be(&pixels, &mut short), 4);
        assert_eq!(&short[..4], &[0x12, 0x34, 0xAB, 0xCD]);

        swap_rgb565_be_in_place(&mut pixels);
        assert_eq!(pixels, [Rgb565(0x3412), Rgb565(0xCDAB), Rgb565(0xFF00)]);
        swap_rgb565_be_in_place(&mut pixels);
        assert_eq!(pixels, [Rgb565(0x1234), Rgb565(0xABCD), Rgb565(0x00FF)]);
    }

    #[test]
    fn csless_mode3_startup_enforces_exact_three_step_ordering_and_error_short_circuit() {
        use embedded_hal::digital::{ErrorKind, ErrorType as PinErr, OutputPin};
        use ravomio_hal::{CSLESS_MODE3_DUMMY_BYTE, HalError, init_csless_mode3_bus};
        use std::cell::RefCell;
        use std::rc::Rc;

        #[derive(Debug, PartialEq, Eq)]
        struct FakePinErr;
        impl embedded_hal::digital::Error for FakePinErr {
            fn kind(&self) -> ErrorKind {
                ErrorKind::Other
            }
        }

        struct RecordingSckPin {
            log: Rc<RefCell<Vec<&'static str>>>,
            is_high: Rc<RefCell<bool>>,
            fail_high: bool,
        }

        impl PinErr for RecordingSckPin {
            type Error = FakePinErr;
        }
        impl OutputPin for RecordingSckPin {
            fn set_low(&mut self) -> Result<(), Self::Error> {
                *self.is_high.borrow_mut() = false;
                self.log.borrow_mut().push("sck_low");
                Ok(())
            }
            fn set_high(&mut self) -> Result<(), Self::Error> {
                if self.fail_high {
                    self.log.borrow_mut().push("sck_high_err");
                    return Err(FakePinErr);
                }
                *self.is_high.borrow_mut() = true;
                self.log.borrow_mut().push("sck_high");
                Ok(())
            }
        }

        // Happy path: exact 3-step order verified.
        let log = Rc::new(RefCell::new(Vec::new()));
        let is_high = Rc::new(RefCell::new(false));
        let sck = RecordingSckPin {
            log: log.clone(),
            is_high: is_high.clone(),
            fail_high: false,
        };

        let log_s2 = log.clone();
        let high_s2 = is_high.clone();
        let log_s3 = log.clone();
        let bus: (&'static str, bool) = init_csless_mode3_bus(
            sck,
            move |dummy| -> Result<&'static str, &'static str> {
                assert_eq!(dummy, CSLESS_MODE3_DUMMY_BYTE);
                assert_eq!(dummy, 0x00);
                assert!(
                    *high_s2.borrow(),
                    "SCK must already be driven HIGH before MOSI-only dummy byte"
                );
                log_s2.borrow_mut().push("mosi_only_dummy_0x00");
                Ok("mosi_spi")
            },
            move |mosi_spi, sck_pin| -> Result<(&'static str, bool), &'static str> {
                assert_eq!(mosi_spi, "mosi_spi");
                assert!(*sck_pin.is_high.borrow());
                log_s3.borrow_mut().push("attach_sck_and_dma");
                Ok((mosi_spi, *sck_pin.is_high.borrow()))
            },
        )
        .unwrap();

        assert_eq!(bus, ("mosi_spi", true));
        assert_eq!(
            *log.borrow(),
            vec!["sck_high", "mosi_only_dummy_0x00", "attach_sck_and_dma"]
        );

        // Pin error in step 1 must short-circuit steps 2 and 3.
        let log_err1 = Rc::new(RefCell::new(Vec::new()));
        let sck_err = RecordingSckPin {
            log: log_err1.clone(),
            is_high: Rc::new(RefCell::new(false)),
            fail_high: true,
        };
        let log_e1_s2 = log_err1.clone();
        let log_e1_s3 = log_err1.clone();
        let res1: Result<(), HalError<&'static str, FakePinErr>> = init_csless_mode3_bus(
            sck_err,
            move |_| {
                log_e1_s2.borrow_mut().push("step2");
                Ok(())
            },
            move |_, _| {
                log_e1_s3.borrow_mut().push("step3");
                Ok(())
            },
        );
        assert_eq!(res1, Err(HalError::Pin(FakePinErr)));
        assert_eq!(*log_err1.borrow(), vec!["sck_high_err"]);

        // Bus error in step 2 must short-circuit step 3.
        let log_err2 = Rc::new(RefCell::new(Vec::new()));
        let sck_ok = RecordingSckPin {
            log: log_err2.clone(),
            is_high: Rc::new(RefCell::new(false)),
            fail_high: false,
        };
        let log_e2_s2 = log_err2.clone();
        let log_e2_s3 = log_err2.clone();
        let res2: Result<(), HalError<&'static str, FakePinErr>> = init_csless_mode3_bus(
            sck_ok,
            move |_| {
                log_e2_s2.borrow_mut().push("step2_err");
                Err::<(), _>("spi_init_failed")
            },
            move |_, _| {
                log_e2_s3.borrow_mut().push("step3");
                Ok(())
            },
        );
        assert_eq!(res2, Err(HalError::Bus("spi_init_failed")));
        assert_eq!(*log_err2.borrow(), vec!["sck_high", "step2_err"]);
    }

    #[test]
    fn st7789_rotation_transforms_round_trip_and_reject_unsupported_madctl() {
        use ravomio_hal::{PanelRotation, St7789Config, UnsupportedRotation};

        let rotations = [
            (PanelRotation::Deg0, 0x00, false),
            (PanelRotation::Deg90, 0x60, true),
            (PanelRotation::Deg180, 0xC0, false),
            (PanelRotation::Deg270, 0xA0, true),
        ];

        for (expected_rot, madctl, swaps) in rotations {
            let cfg = St7789Config {
                width: 284,
                height: 240,
                x_offset: 18,
                y_offset: 0,
                madctl: madctl | 0x08, // include BGR bit to ensure only MY/MX/MV are checked
                invert_colors: true,
            };
            assert_eq!(cfg.rotation(), Ok(expected_rot));
            assert_eq!(expected_rot.madctl_bits(), madctl);
            assert_eq!(expected_rot.swaps_axes(), swaps);

            // Corners, center, and a non-square local window (47x42 at (10, 20)).
            let samples = [
                (0, 0),
                (cfg.width - 1, 0),
                (0, cfg.height - 1),
                (cfg.width - 1, cfg.height - 1),
                (cfg.width / 2, cfg.height / 2),
                (10, 20),
                (56, 20),
                (10, 61),
                (56, 61),
            ];

            for (lx, ly) in samples {
                let (px, py) = cfg.logical_to_panel(lx, ly).unwrap();
                let back = cfg.panel_to_logical(px, py).unwrap();
                assert_eq!(
                    back,
                    (lx, ly),
                    "round-trip failed for {:?} at ({lx}, {ly}) -> ({px}, {py})",
                    expected_rot
                );
            }

            // GRAM window applies panel offsets identically across rotations.
            let win = IRect::new(10, 20, 47, 42);
            assert_eq!(cfg.window_to_gram(win), (28, 20, 74, 61));
        }

        // Unsupported (MY, MX, MV) combinations return a diagnosable error.
        for bad_madctl in [0x20u8, 0x40, 0x80, 0xE0, 0x28] {
            let cfg = St7789Config {
                madctl: bad_madctl,
                ..St7789Config::catcat_284x240()
            };
            let err = UnsupportedRotation { madctl: bad_madctl };
            assert_eq!(cfg.rotation(), Err(err));
            assert_eq!(cfg.logical_to_panel(0, 0), Err(err));
            assert_eq!(cfg.panel_to_logical(0, 0), Err(err));
        }
    }
}

mod dma_recovery {
    use ravomio_hal::{
        DMA_MIN_BYTES, DmaDispatch, DmaFailureStage, StreamingDisplaySink,
        stream_strips_ping_pong_recoverable,
    };
    use ravomio_ui::accel::AsyncDisplaySink;
    use ravomio_ui::{IRect, Rgb565};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FaultErr {
        Window,
        Start,
        Timeout,
    }

    #[derive(Clone, Copy)]
    struct FaultPlan {
        fail_begin: bool,
        fail_start_on_strip: Option<usize>,
        fail_wait_on_call: Option<usize>,
    }

    impl FaultPlan {
        const fn none() -> Self {
            Self {
                fail_begin: false,
                fail_start_on_strip: None,
                fail_wait_on_call: None,
            }
        }
    }

    struct FaultInjectSink {
        width: i32,
        height: i32,
        framebuffer: Vec<Rgb565>,
        active_window: IRect,
        cursor_y: i32,
        begin_calls: usize,
        start_calls: usize,
        wait_calls: usize,
        busy: bool,
        plan: FaultPlan,
    }

    impl FaultInjectSink {
        fn new(width: i32, height: i32, plan: FaultPlan) -> Self {
            Self {
                width,
                height,
                framebuffer: vec![Rgb565::BLACK; (width * height) as usize],
                active_window: IRect::EMPTY,
                cursor_y: 0,
                begin_calls: 0,
                start_calls: 0,
                wait_calls: 0,
                busy: false,
                plan,
            }
        }

        fn write_pixels(&mut self, pixels: &[Rgb565]) {
            let w = self.active_window.width() as usize;
            let rows = pixels.len() / w;
            for r in 0..rows {
                let y = self.cursor_y + r as i32;
                let dst_start = (y * self.width + self.active_window.x0) as usize;
                let src_start = r * w;
                self.framebuffer[dst_start..dst_start + w]
                    .copy_from_slice(&pixels[src_start..src_start + w]);
            }
            self.cursor_y += rows as i32;
        }
    }

    impl AsyncDisplaySink<Rgb565> for FaultInjectSink {
        type Error = FaultErr;

        fn start_dma(&mut self, rect: IRect, pixels: &[Rgb565]) -> Result<(), Self::Error> {
            let clipped = self.begin_window(rect)?;
            if clipped.is_empty() {
                return Ok(());
            }
            self.write_window_strip(pixels)?;
            Ok(())
        }

        fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
            self.wait_calls += 1;
            if self.plan.fail_wait_on_call == Some(self.wait_calls) {
                // Simulate prolonged busy / timeout: DMA is still busy and not confirmed stopped.
                return Err(FaultErr::Timeout);
            }
            self.busy = false;
            Ok(())
        }
    }

    impl StreamingDisplaySink for FaultInjectSink {
        fn bounds(&self) -> IRect {
            IRect::new(0, 0, self.width, self.height)
        }

        fn begin_window(&mut self, rect: IRect) -> Result<IRect, Self::Error> {
            self.begin_calls += 1;
            assert!(!self.busy, "cannot open window while DMA is still busy");
            if self.plan.fail_begin {
                return Err(FaultErr::Window);
            }
            let clipped = rect.intersect(self.bounds());
            self.active_window = clipped;
            self.cursor_y = clipped.y0;
            Ok(clipped)
        }

        fn write_window_strip(&mut self, pixels: &[Rgb565]) -> Result<DmaDispatch, Self::Error> {
            self.start_calls += 1;
            assert!(!self.busy, "cannot reuse/start DMA while previous strip is busy");
            if self.plan.fail_start_on_strip == Some(self.start_calls) {
                return Err(FaultErr::Start);
            }
            if pixels.is_empty() {
                return Ok(DmaDispatch::Empty);
            }
            self.write_pixels(pixels);
            if pixels.len() * 2 < DMA_MIN_BYTES {
                Ok(DmaDispatch::DirectFifo)
            } else {
                self.busy = true;
                Ok(DmaDispatch::AsyncDma)
            }
        }
    }

    fn pattern_pixel(x: i32, y: i32) -> Rgb565 {
        Rgb565(((x as u16) << 5) ^ ((y as u16) * 17) ^ 0x05A3)
    }

    fn render_pattern(stripe: IRect, out: &mut [Rgb565]) {
        let w = stripe.width() as usize;
        for row in 0..stripe.height() {
            let y = stripe.y0 + row;
            for col in 0..stripe.width() {
                let x = stripe.x0 + col;
                out[(row as usize) * w + col as usize] = pattern_pixel(x, y);
            }
        }
    }

    #[test]
    fn fault_injection_across_all_dma_stages_recovers_to_exact_reference_frame() {
        let rect = IRect::new(0, 0, 20, 6); // 3 strips of 20x2 (40 px = 80 B >= DMA_MIN_BYTES)
        let mut ref_sink = FaultInjectSink::new(20, 6, FaultPlan::none());
        let mut buf_a = [Rgb565::BLACK; 40];
        let mut buf_b = [Rgb565::BLACK; 40];
        let ref_stats = stream_strips_ping_pong_recoverable(
            &mut ref_sink,
            rect,
            &mut buf_a,
            &mut buf_b,
            render_pattern,
        )
        .unwrap();
        assert_eq!(ref_stats.strips, 3);
        assert_eq!(ref_stats.dma_strips, 3);
        assert_eq!(ref_stats.overlapped_strips, 2);
        // Normal path opens exactly ONE window (no extra full-screen flush).
        assert_eq!(ref_sink.begin_calls, 1);

        let cases = [
            (
                "begin_window",
                FaultPlan {
                    fail_begin: true,
                    ..FaultPlan::none()
                },
                DmaFailureStage::BeginWindow,
                FaultErr::Window,
                IRect::new(0, 0, 20, 6),
                true,
                0,
            ),
            (
                "start_transfer_strip_2",
                FaultPlan {
                    fail_start_on_strip: Some(2),
                    ..FaultPlan::none()
                },
                DmaFailureStage::StartTransfer,
                FaultErr::Start,
                IRect::new(0, 2, 20, 4),
                true,
                1,
            ),
            (
                "wait_idle_timeout",
                FaultPlan {
                    fail_wait_on_call: Some(1),
                    ..FaultPlan::none()
                },
                DmaFailureStage::WaitIdle,
                FaultErr::Timeout,
                IRect::new(0, 0, 20, 6),
                false,
                1,
            ),
            (
                "finish_idle_timeout",
                FaultPlan {
                    fail_wait_on_call: Some(3),
                    ..FaultPlan::none()
                },
                DmaFailureStage::FinishIdle,
                FaultErr::Timeout,
                IRect::new(0, 4, 20, 2),
                false,
                3,
            ),
        ];

        for (name, plan, expected_stage, expected_err, expected_region, expected_idle, expected_waits) in cases {
            let mut sink = FaultInjectSink::new(20, 6, plan);
            let err = stream_strips_ping_pong_recoverable(
                &mut sink,
                rect,
                &mut buf_a,
                &mut buf_b,
                render_pattern,
            )
            .expect_err(name);

            assert_eq!(err.stage, expected_stage, "{name}: stage");
            assert_eq!(err.error, expected_err, "{name}: error");
            assert_eq!(err.invalid_region, expected_region, "{name}: invalid_region");
            assert_eq!(err.dma_idle_confirmed, expected_idle, "{name}: dma_idle_confirmed");
            assert_eq!(err.can_reuse_buffers(), expected_idle, "{name}: can_reuse_buffers");
            assert_eq!(sink.wait_calls, expected_waits, "{name}: no infinite retry");

            // Clear fault plan and recover: when DMA idle wasn't confirmed, wait before reusing buffers.
            sink.plan = FaultPlan::none();
            if !err.can_reuse_buffers() {
                assert!(sink.busy, "{name}: DMA must still be marked busy before confirmation");
                sink.wait_dma_idle().unwrap();
                assert!(!sink.busy, "{name}: DMA must be idle after confirmation");
            }

            let recovered = stream_strips_ping_pong_recoverable(
                &mut sink,
                err.invalid_region,
                &mut buf_a,
                &mut buf_b,
                render_pattern,
            )
            .unwrap();
            assert_eq!(recovered.clipped, err.invalid_region, "{name}: recovered region");
            assert_eq!(
                sink.framebuffer, ref_sink.framebuffer,
                "{name}: recovered pixels must match full reference"
            );
        }
    }
}

/// Reproducible host-side GPIO keypad bounce & debounce trace verification (Issue #55).
///
/// NOTE: All latencies measured here use a simulated monotonic clock (`SimClock`) in host tests.
/// Real board-level measurements (e.g. STM32/ESP32 contact bounce duration and ISR jitter) must
/// be tracked separately on hardware.
mod gpio_debounce_trace_tests {
    use super::*;
    use embedded_hal::digital::{Error as PinError, ErrorKind, ErrorType, InputPin};
    use ravomio_hal::{GpioKeypad, KeypadPinError};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SimPinError;

    impl PinError for SimPinError {
        fn kind(&self) -> ErrorKind {
            ErrorKind::Other
        }
    }

    #[derive(Clone, Default)]
    struct SimPinState {
        high: bool,
        fail: bool,
    }

    #[derive(Clone)]
    struct SimPin(Rc<RefCell<SimPinState>>);

    impl SimPin {
        fn new_high() -> Self {
            Self(Rc::new(RefCell::new(SimPinState {
                high: true,
                fail: false,
            })))
        }

        fn set_high(&self, high: bool) {
            self.0.borrow_mut().high = high;
        }

        fn set_fail(&self, fail: bool) {
            self.0.borrow_mut().fail = fail;
        }
    }

    impl ErrorType for SimPin {
        type Error = SimPinError;
    }

    impl InputPin for SimPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            let s = self.0.borrow();
            if s.fail {
                Err(SimPinError)
            } else {
                Ok(s.high)
            }
        }

        fn is_low(&mut self) -> Result<bool, Self::Error> {
            self.is_high().map(|h| !h)
        }
    }

    struct SimDebouncePin {
        raw: SimPin,
        stable_high: bool,
        candidate_high: bool,
        candidate_since_ms: u32,
        debounce_ms: u32,
    }

    impl SimDebouncePin {
        fn new(raw: SimPin, debounce_ms: u32, initial_high: bool) -> Self {
            Self {
                raw,
                stable_high: initial_high,
                candidate_high: initial_high,
                candidate_since_ms: 0,
                debounce_ms,
            }
        }

        fn sample(&mut self, now_ms: u32) -> Result<bool, SimPinError> {
            let level = self.raw.is_high()?;
            if level != self.candidate_high {
                self.candidate_high = level;
                self.candidate_since_ms = now_ms;
            } else if now_ms.saturating_sub(self.candidate_since_ms) >= self.debounce_ms {
                self.stable_high = level;
            }
            Ok(self.stable_high)
        }
    }

    #[test]
    fn bounce_short_press_and_long_press_produce_exact_single_events() {
        const DEBOUNCE_MS: u32 = 20;

        let raw_next = SimPin::new_high();
        let raw_prev = SimPin::new_high();
        let raw_confirm = SimPin::new_high();

        let filtered_next = SimPin::new_high();
        let filtered_prev = SimPin::new_high();
        let filtered_confirm = SimPin::new_high();

        let mut d_next = SimDebouncePin::new(raw_next.clone(), DEBOUNCE_MS, true);
        let mut kp = GpioKeypad::new_active_low(
            filtered_next.clone(),
            filtered_prev,
            filtered_confirm,
        );

        let mut events: Vec<(u32, PalEvent)> = Vec::new();
        let press_start_ms = 10u32;

        // Simulate 1ms ticks from t=0..=600ms:
        // - 0..10ms: idle high
        // - 10..15ms: mechanical press bounce (alternating low/high)
        // - 15..500ms: steady low (covers both short press and long hold)
        // - 500..508ms: mechanical release bounce (alternating high/low)
        // - 508..600ms: steady high (released)
        for t in 0..=600u32 {
            let next_high = match t {
                0..10 => true,
                10..15 => (t - 10) % 2 == 1,
                15..500 => false,
                500..508 => (t - 500) % 2 == 0,
                _ => true,
            };
            raw_next.set_high(next_high);

            let stable = d_next.sample(t).unwrap();
            filtered_next.set_high(stable);

            if let Some(ev) = kp.poll_event().unwrap() {
                events.push((t, ev));
            }
        }

        // Exactly one rising-edge event emitted for the entire press+hold+release cycle.
        assert_eq!(events.len(), 1);
        let (event_t, event) = events[0];
        assert_eq!(event, PalEvent::FocusNext);
        // Steady low started at t=14ms (last bounce high at t=13ms); with 20ms threshold,
        // first event fires at t=34ms (latency from press_start = 24ms, from steady = 20ms).
        assert_eq!(event_t, 34);
        assert_eq!(event_t - press_start_ms, 24);

        // No stuck key: a second clean press after release triggers exactly once again.
        raw_prev.set_high(true);
        raw_confirm.set_high(true);
        filtered_next.set_high(false);
        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::FocusNext));
        assert_eq!(kp.poll_event().unwrap(), None);
        filtered_next.set_high(true);
        assert_eq!(kp.poll_event().unwrap(), None);
    }

    #[test]
    fn simultaneous_multi_key_changes_queue_in_order_without_stuck_keys() {
        let next = SimPin::new_high();
        let prev = SimPin::new_high();
        let confirm = SimPin::new_high();

        let mut kp = GpioKeypad::new_active_low(next.clone(), prev.clone(), confirm.clone());

        // All three buttons pressed simultaneously.
        next.set_high(false);
        prev.set_high(false);
        confirm.set_high(false);

        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::FocusNext));
        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::FocusPrev));
        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::Confirm));
        assert_eq!(kp.poll_event().unwrap(), None);

        // Release all three and verify no stuck keys on re-press.
        next.set_high(true);
        prev.set_high(true);
        confirm.set_high(true);
        assert_eq!(kp.poll_event().unwrap(), None);

        prev.set_high(false);
        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::FocusPrev));
        assert_eq!(kp.poll_event().unwrap(), None);
    }

    #[test]
    fn debounce_threshold_boundary_rejects_below_and_accepts_at_threshold() {
        const DEBOUNCE_MS: u32 = 20;

        let raw = SimPin::new_high();
        let mut debouncer = SimDebouncePin::new(raw.clone(), DEBOUNCE_MS, true);

        // Initial sample at t=0 establishes idle high.
        assert!(debouncer.sample(0).unwrap());

        // Edge falls low at t=10ms.
        raw.set_high(false);
        assert!(debouncer.sample(10).unwrap());

        // At debounce_ms - 1 (t=29ms): must NOT accept yet.
        assert!(debouncer.sample(10 + DEBOUNCE_MS - 1).unwrap());

        // At exact debounce_ms (t=30ms): must accept (latency = 20ms).
        assert!(!debouncer.sample(10 + DEBOUNCE_MS).unwrap());
    }

    #[test]
    fn gpio_keypad_recovers_from_transient_pin_errors_without_corrupting_state() {
        let next = SimPin::new_high();
        let prev = SimPin::new_high();
        let confirm = SimPin::new_high();

        let mut kp = GpioKeypad::new_active_low(next.clone(), prev.clone(), confirm.clone());

        // Inject transient error on each pin in turn.
        next.set_fail(true);
        assert_eq!(kp.poll_event(), Err(KeypadPinError::NextPin));
        next.set_fail(false);

        prev.set_fail(true);
        assert_eq!(kp.poll_event(), Err(KeypadPinError::PrevPin));
        prev.set_fail(false);

        confirm.set_fail(true);
        assert_eq!(kp.poll_event(), Err(KeypadPinError::ConfirmPin));
        confirm.set_fail(false);

        // Keypad immediately resumes normal operation with no corrupted held_mask.
        next.set_high(false);
        assert_eq!(kp.poll_event().unwrap(), Some(PalEvent::FocusNext));
        assert_eq!(kp.poll_event().unwrap(), None);
        next.set_high(true);
        assert_eq!(kp.poll_event().unwrap(), None);
    }
}

mod te_sync {
    use ravomio_hal::te::{NoTe, TeClock, TeConfig, TePolarity, TeSignal, TeSync, TeWaitOutcome};

    struct SimClock {
        now: u32,
        step: u32,
        polls: u32,
    }

    impl SimClock {
        fn new(step: u32) -> Self {
            Self {
                now: 0,
                step,
                polls: 0,
            }
        }
    }

    impl TeClock for SimClock {
        fn now_us(&mut self) -> u32 {
            self.polls += 1;
            let t = self.now;
            self.now = self.now.wrapping_add(self.step);
            t
        }
    }

    struct SimSignal {
        samples: &'static [bool],
        idx: usize,
    }

    impl SimSignal {
        fn new(samples: &'static [bool]) -> Self {
            Self { samples, idx: 0 }
        }
    }

    impl TeSignal for SimSignal {
        fn is_high(&mut self) -> bool {
            let v = self
                .samples
                .get(self.idx)
                .copied()
                .unwrap_or_else(|| self.samples.last().copied().unwrap_or(false));
            self.idx = self.idx.saturating_add(1);
            v
        }
    }

    #[test]
    fn te_sync_handles_normal_edge_falling_edge_and_already_active() {
        let mut te = TeSync::new(TeConfig::enabled(5_000));
        let mut clock = SimClock::new(500);

        // Normal rising edge: low -> low -> high
        let mut sig = SimSignal::new(&[false, false, true]);
        let out = te.wait_frame(&mut sig, &mut clock);
        assert!(out.is_synced());
        assert_eq!(out, TeWaitOutcome::Synced { waited_us: 1_000 });

        // Already high at start: must wait for idle (low) then next rising edge (high)
        let mut sig2 = SimSignal::new(&[true, true, false, true]);
        let mut clock2 = SimClock::new(500);
        let out2 = te.wait_frame(&mut sig2, &mut clock2);
        assert_eq!(out2, TeWaitOutcome::Synced { waited_us: 1_500 });

        // Falling edge polarity: high -> low
        let mut te_fall = TeSync::new(TeConfig::enabled(5_000).with_polarity(TePolarity::Falling));
        let mut sig3 = SimSignal::new(&[true, true, false]);
        let mut clock3 = SimClock::new(500);
        let out3 = te_fall.wait_frame(&mut sig3, &mut clock3);
        assert_eq!(out3, TeWaitOutcome::Synced { waited_us: 1_000 });

        assert_eq!(te.stats().synced, 2);
        assert_eq!(te.stats().timed_out, 0);
        assert_eq!(te.stats().total_waited_us, 2_500);
        assert_eq!(te.stats().last_waited_us, 1_500);
    }

    #[test]
    fn te_sync_handles_missing_stuck_late_and_unsupported() {
        // Missing edge (stuck low) hits timeout instead of blocking forever
        let mut te = TeSync::new(TeConfig::enabled(2_000));
        let mut clock = SimClock::new(500);
        let mut stuck_low = SimSignal::new(&[false]);
        let out = te.wait_frame(&mut stuck_low, &mut clock);
        assert!(out.is_timed_out());
        assert_eq!(out, TeWaitOutcome::TimedOut { waited_us: 2_000 });

        // Stuck high hits timeout
        let mut clock_hi = SimClock::new(500);
        let mut stuck_high = SimSignal::new(&[true]);
        let out_hi = te.wait_frame(&mut stuck_high, &mut clock_hi);
        assert_eq!(out_hi, TeWaitOutcome::TimedOut { waited_us: 2_000 });

        // Late edge (arrives after timeout budget) returns TimedOut
        let mut clock_late = SimClock::new(1_000);
        let mut late_sig = SimSignal::new(&[false, false, false, false, true]);
        let out_late = te.wait_frame(&mut late_sig, &mut clock_late);
        assert_eq!(out_late, TeWaitOutcome::TimedOut { waited_us: 2_000 });

        assert_eq!(te.stats().timed_out, 3);
        assert_eq!(te.stats().synced, 0);

        // Unsupported / disabled does zero clock polls
        let mut disabled = TeSync::disabled();
        let mut clock_off = SimClock::new(500);
        let mut no_te = NoTe;
        let out_off = disabled.wait_frame(&mut no_te, &mut clock_off);
        assert_eq!(out_off, TeWaitOutcome::Unsupported);
        assert_eq!(out_off.waited_us(), 0);
        assert_eq!(clock_off.polls, 0);
        assert_eq!(disabled.stats().unsupported, 1);
    }
}
