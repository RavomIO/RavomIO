//! Host-side bus-swap integration tests for Issue #186.
//!
//! Models a shared bus router connecting a display peripheral (driven by the real
//! [`ravomio_hal::St7789`] driver) and a touch slave peripheral on the same bus.
//! Peripherals can be swapped per board configuration between `Normal`, `Missing`,
//! and `Delayed` responses without changing the driver scenario.
//!
//! **Electrical characteristics NOT covered by this host simulation:**
//! - Signal integrity (rise/fall times, ringing, reflections, bus capacitance)
//! - Pull-up / pull-down resistor sizing and open-drain slew rates
//! - CS setup/hold timing margins, clock jitter, and SPI mode skew
//! - Cross-talk, EMI/EMC, ground bounce, and brown-out recovery

use std::cell::RefCell;
use std::rc::Rc;

use embedded_hal::delay::DelayNs;
use embedded_hal::digital::{ErrorType as PinErrorType, OutputPin};
use embedded_hal::spi::{Error as SpiError, ErrorKind, ErrorType as SpiErrorType, Operation, SpiDevice};
use ravomio_hal::{NoPin, St7789, St7789Config};
use ravomio_ui::pixel::{Color, Rgb565};
use ravomio_ui::{render_strips, DamageList, IRect};

/// Simulated bus error distinguishing missing devices, delayed responses, and bad routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusError {
    MissingDevice(u8),
    DelayedBusy { addr: u8, remaining: u8 },
    UnmappedTarget(u8),
}

impl SpiError for BusError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::MissingDevice(_) => ErrorKind::ChipSelectFault,
            Self::DelayedBusy { .. } => ErrorKind::Other,
            Self::UnmappedTarget(_) => ErrorKind::Other,
        }
    }
}

/// Logical device role on the shared bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceRole {
    Display,
    Touch,
}

/// Configurable peripheral response mode for board-level bus swapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceBehavior {
    Normal,
    Missing,
    Delayed { remaining_waits: u8 },
}

/// Recorded transaction outcome for ordering and attribution checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxOutcome {
    Ok,
    Err(BusError),
}

/// Ordered log entry emitted by the bus router.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TxRecord {
    seq: usize,
    cs: u8,
    role: Option<DeviceRole>,
    is_cmd: Option<bool>,
    bytes: usize,
    outcome: TxOutcome,
}

/// Minimal display peripheral model capturing DC state and received bytes.
#[derive(Debug)]
struct DisplayPeripheral {
    cs: u8,
    behavior: DeviceBehavior,
    cmd_bytes: Vec<u8>,
    data_bytes: Vec<u8>,
    tx_count: usize,
}

impl DisplayPeripheral {
    fn new(cs: u8, behavior: DeviceBehavior) -> Self {
        Self {
            cs,
            behavior,
            cmd_bytes: Vec::new(),
            data_bytes: Vec::new(),
            tx_count: 0,
        }
    }

    fn handle_write(&mut self, is_cmd: bool, bytes: &[u8]) -> Result<(), BusError> {
        match &mut self.behavior {
            DeviceBehavior::Normal => {
                if is_cmd {
                    self.cmd_bytes.extend_from_slice(bytes);
                } else {
                    self.data_bytes.extend_from_slice(bytes);
                }
                self.tx_count += 1;
                Ok(())
            }
            DeviceBehavior::Missing => Err(BusError::MissingDevice(self.cs)),
            DeviceBehavior::Delayed { remaining_waits } => {
                if *remaining_waits > 0 {
                    *remaining_waits -= 1;
                    Err(BusError::DelayedBusy {
                        addr: self.cs,
                        remaining: *remaining_waits,
                    })
                } else {
                    self.behavior = DeviceBehavior::Normal;
                    if is_cmd {
                        self.cmd_bytes.extend_from_slice(bytes);
                    } else {
                        self.data_bytes.extend_from_slice(bytes);
                    }
                    self.tx_count += 1;
                    Ok(())
                }
            }
        }
    }
}

/// Touch slave peripheral sharing the same bus router.
#[derive(Debug)]
struct TouchPeripheral {
    cs: u8,
    behavior: DeviceBehavior,
    last_sample: [u8; 4],
    tx_count: usize,
}

impl TouchPeripheral {
    fn new(cs: u8, behavior: DeviceBehavior, sample: [u8; 4]) -> Self {
        Self {
            cs,
            behavior,
            last_sample: sample,
            tx_count: 0,
        }
    }

    fn handle_read(&mut self, buf: &mut [u8]) -> Result<(), BusError> {
        match &mut self.behavior {
            DeviceBehavior::Normal => {
                let n = buf.len().min(self.last_sample.len());
                buf[..n].copy_from_slice(&self.last_sample[..n]);
                self.tx_count += 1;
                Ok(())
            }
            DeviceBehavior::Missing => Err(BusError::MissingDevice(self.cs)),
            DeviceBehavior::Delayed { remaining_waits } => {
                if *remaining_waits > 0 {
                    *remaining_waits -= 1;
                    Err(BusError::DelayedBusy {
                        addr: self.cs,
                        remaining: *remaining_waits,
                    })
                } else {
                    self.behavior = DeviceBehavior::Normal;
                    let n = buf.len().min(self.last_sample.len());
                    buf[..n].copy_from_slice(&self.last_sample[..n]);
                    self.tx_count += 1;
                    Ok(())
                }
            }
        }
    }
}

/// Board-level routing configuration mapping CS lines to peripherals.
#[derive(Debug, Clone, Copy)]
struct BoardBusConfig {
    display_cs: u8,
    touch_cs: u8,
    display_behavior: DeviceBehavior,
    touch_behavior: DeviceBehavior,
}

/// Shared bus router with CS routing, error isolation, and transaction logging.
#[derive(Debug)]
struct SharedBusRouter {
    display: DisplayPeripheral,
    touch: TouchPeripheral,
    dc_is_cmd: bool,
    log: Vec<TxRecord>,
}

impl SharedBusRouter {
    fn from_config(cfg: BoardBusConfig) -> Rc<RefCell<Self>> {
        assert_ne!(cfg.display_cs, cfg.touch_cs, "CS lines must be distinct");
        Rc::new(RefCell::new(Self {
            display: DisplayPeripheral::new(cfg.display_cs, cfg.display_behavior),
            touch: TouchPeripheral::new(cfg.touch_cs, cfg.touch_behavior, [0x01, 0x20, 0x30, 0x7F]),
            dc_is_cmd: false,
            log: Vec::new(),
        }))
    }

    fn route_write(&mut self, cs: u8, bytes: &[u8]) -> Result<(), BusError> {
        let seq = self.log.len();
        let (role, outcome) = if cs == self.display.cs {
            let res = self.display.handle_write(self.dc_is_cmd, bytes);
            (
                Some(DeviceRole::Display),
                res.map(|()| TxOutcome::Ok).unwrap_or_else(TxOutcome::Err),
            )
        } else {
            let err = BusError::UnmappedTarget(cs);
            (None, TxOutcome::Err(err))
        };
        self.log.push(TxRecord {
            seq,
            cs,
            role,
            is_cmd: role.map(|_| self.dc_is_cmd),
            bytes: bytes.len(),
            outcome,
        });
        match outcome {
            TxOutcome::Ok => Ok(()),
            TxOutcome::Err(e) => Err(e),
        }
    }

    fn route_read(&mut self, cs: u8, buf: &mut [u8]) -> Result<(), BusError> {
        let seq = self.log.len();
        let (role, outcome) = if cs == self.touch.cs {
            let res = self.touch.handle_read(buf);
            (
                Some(DeviceRole::Touch),
                res.map(|()| TxOutcome::Ok).unwrap_or_else(TxOutcome::Err),
            )
        } else {
            let err = BusError::UnmappedTarget(cs);
            (None, TxOutcome::Err(err))
        };
        self.log.push(TxRecord {
            seq,
            cs,
            role,
            is_cmd: None,
            bytes: buf.len(),
            outcome,
        });
        match outcome {
            TxOutcome::Ok => Ok(()),
            TxOutcome::Err(e) => Err(e),
        }
    }
}

/// SPI handle bound to a single CS line on [`SharedBusRouter`].
struct RoutedSpi {
    router: Rc<RefCell<SharedBusRouter>>,
    cs: u8,
}

impl SpiErrorType for RoutedSpi {
    type Error = BusError;
}

impl SpiDevice for RoutedSpi {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        for op in operations {
            match op {
                Operation::Write(bytes) => self.router.borrow_mut().route_write(self.cs, bytes)?,
                Operation::Read(buf) => self.router.borrow_mut().route_read(self.cs, buf)?,
                Operation::Transfer(read, write) => {
                    self.router.borrow_mut().route_write(self.cs, write)?;
                    self.router.borrow_mut().route_read(self.cs, read)?;
                }
                Operation::TransferInPlace(buf) => {
                    let copy = buf.to_vec();
                    self.router.borrow_mut().route_write(self.cs, &copy)?;
                }
                Operation::DelayNs(_) => {}
            }
        }
        Ok(())
    }
}

/// Shared DC pin that updates the router's command/data state.
struct SharedDcPin {
    router: Rc<RefCell<SharedBusRouter>>,
}

impl PinErrorType for SharedDcPin {
    type Error = core::convert::Infallible;
}

impl OutputPin for SharedDcPin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.router.borrow_mut().dc_is_cmd = true;
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.router.borrow_mut().dc_is_cmd = false;
        Ok(())
    }
}

struct NoDelay;

impl DelayNs for NoDelay {
    fn delay_ns(&mut self, _ns: u32) {}
}

type ScenarioResult = (
    Result<(), BusError>,
    Result<[u8; 4], BusError>,
    Rc<RefCell<SharedBusRouter>>,
);

/// Runs the same display + touch board scenario regardless of swapped peripheral behavior.
fn run_board_scenario(cfg: BoardBusConfig) -> ScenarioResult {
    let router = SharedBusRouter::from_config(cfg);
    let display_spi = RoutedSpi {
        router: Rc::clone(&router),
        cs: cfg.display_cs,
    };
    let dc = SharedDcPin {
        router: Rc::clone(&router),
    };
    let mut display = St7789::new(display_spi, dc, NoPin, St7789Config::catcat_284x240());
    let init_res = display.init(&mut NoDelay).map_err(|e| match e {
        ravomio_hal::HalError::Bus(b) => b,
        ravomio_hal::HalError::Pin(_) => unreachable!(),
    });
    let display_res = init_res.and_then(|()| {
        let mut strip = [Rgb565::BLACK; 16];
        let mut dmg = DamageList::<2>::new();
        dmg.push(IRect::new(0, 0, 2, 2));
        render_strips(&dmg, Color::WHITE, &mut strip, &mut display, |_c| {})
            .map(|_| ())
            .map_err(|e| match e {
                ravomio_hal::HalError::Bus(b) => b,
                ravomio_hal::HalError::Pin(_) => unreachable!(),
            })
    });

    let mut touch_spi = RoutedSpi {
        router: Rc::clone(&router),
        cs: cfg.touch_cs,
    };
    let mut sample = [0u8; 4];
    let touch_res = touch_spi.read(&mut sample).map(|()| sample);

    (display_res, touch_res, router)
}

#[test]
fn normal_devices_route_cleanly_in_order() {
    let cfg = BoardBusConfig {
        display_cs: 1,
        touch_cs: 2,
        display_behavior: DeviceBehavior::Normal,
        touch_behavior: DeviceBehavior::Normal,
    };
    let (disp_res, touch_res, router) = run_board_scenario(cfg);
    assert_eq!(disp_res, Ok(()));
    assert_eq!(touch_res, Ok([0x01, 0x20, 0x30, 0x7F]));

    let r = router.borrow();
    assert!(!r.display.cmd_bytes.is_empty());
    assert!(r.display.data_bytes.len() >= 8);
    assert_eq!(r.touch.tx_count, 1);

    // Every log entry is strictly monotonic and attributed to the right CS/role.
    for (i, rec) in r.log.iter().enumerate() {
        assert_eq!(rec.seq, i);
        assert_eq!(rec.outcome, TxOutcome::Ok);
        match rec.role {
            Some(DeviceRole::Display) => assert_eq!(rec.cs, 1),
            Some(DeviceRole::Touch) => assert_eq!(rec.cs, 2),
            None => panic!("unexpected unmapped transaction: {rec:?}"),
        }
    }
    // Touch read happens after all display writes.
    assert_eq!(r.log.last().unwrap().role, Some(DeviceRole::Touch));
}

#[test]
fn missing_touch_does_not_break_display_and_vice_versa() {
    // Missing touch, healthy display.
    let cfg_missing_touch = BoardBusConfig {
        display_cs: 1,
        touch_cs: 2,
        display_behavior: DeviceBehavior::Normal,
        touch_behavior: DeviceBehavior::Missing,
    };
    let (disp_res, touch_res, router) = run_board_scenario(cfg_missing_touch);
    assert_eq!(disp_res, Ok(()));
    assert_eq!(touch_res, Err(BusError::MissingDevice(2)));
    assert!(router.borrow().display.tx_count > 0);
    assert_eq!(router.borrow().touch.tx_count, 0);

    // Missing display, healthy touch.
    let cfg_missing_display = BoardBusConfig {
        display_cs: 1,
        touch_cs: 2,
        display_behavior: DeviceBehavior::Missing,
        touch_behavior: DeviceBehavior::Normal,
    };
    let (disp_res, touch_res, router) = run_board_scenario(cfg_missing_display);
    assert_eq!(disp_res, Err(BusError::MissingDevice(1)));
    assert_eq!(touch_res, Ok([0x01, 0x20, 0x30, 0x7F]));
    assert_eq!(router.borrow().display.tx_count, 0);
    assert_eq!(router.borrow().touch.tx_count, 1);
}

#[test]
fn delayed_device_retries_then_succeeds_without_affecting_sibling() {
    let cfg = BoardBusConfig {
        display_cs: 1,
        touch_cs: 2,
        display_behavior: DeviceBehavior::Normal,
        touch_behavior: DeviceBehavior::Delayed { remaining_waits: 2 },
    };
    let (disp_res, touch_res, router) = run_board_scenario(cfg);
    assert_eq!(disp_res, Ok(()));
    assert_eq!(
        touch_res,
        Err(BusError::DelayedBusy {
            addr: 2,
            remaining: 1
        })
    );

    // Retry touch on the same bus until ready.
    let mut touch_spi = RoutedSpi {
        router: Rc::clone(&router),
        cs: cfg.touch_cs,
    };
    let mut buf = [0u8; 4];
    assert_eq!(
        touch_spi.read(&mut buf),
        Err(BusError::DelayedBusy {
            addr: 2,
            remaining: 0
        })
    );
    assert_eq!(touch_spi.read(&mut buf), Ok(()));
    assert_eq!(buf, [0x01, 0x20, 0x30, 0x7F]);
    assert_eq!(router.borrow().touch.tx_count, 1);
}

#[test]
fn unmapped_cs_is_isolated_and_logged() {
    let router = SharedBusRouter::from_config(BoardBusConfig {
        display_cs: 1,
        touch_cs: 2,
        display_behavior: DeviceBehavior::Normal,
        touch_behavior: DeviceBehavior::Normal,
    });
    let mut bogus_spi = RoutedSpi {
        router: Rc::clone(&router),
        cs: 9,
    };
    let err = bogus_spi.write(&[0xAA]);
    assert_eq!(err, Err(BusError::UnmappedTarget(9)));

    let r = router.borrow();
    assert_eq!(r.display.tx_count, 0);
    assert_eq!(r.touch.tx_count, 0);
    assert_eq!(r.log.len(), 1);
    assert_eq!(r.log[0].role, None);
    assert_eq!(r.log[0].cs, 9);
}
