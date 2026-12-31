use ravomio_hal::spi_clock::{
    ClockChangeStatus, SpiClockError, SpiClockGuard, SpiClockPolicy, compute_spi_divider,
};

#[test]
fn fixed_policy_rejects_runtime_clock_switch() {
    let mut guard = SpiClockGuard::new(SpiClockPolicy::Fixed, 80_000_000, 40_000_000).unwrap();
    assert_eq!(guard.divider(), 2);
    assert_eq!(guard.actual_hz(), 40_000_000);
    assert_eq!(
        guard.request_clock_change(40_000_000),
        Err(SpiClockError::Unsupported)
    );
    assert_eq!(guard.periph_clk_hz(), 80_000_000);
}

#[test]
fn non_divisible_target_rounds_divider_up_and_respects_panel_ceiling() {
    // 100 MHz / 40 MHz -> div_ceil = 3 -> actual = 33.333 MHz <= 40 MHz
    let (div, actual) = compute_spi_divider(100_000_000, 40_000_000, 1, 256).unwrap();
    assert_eq!(div, 3);
    assert_eq!(actual, 33_333_333);
    assert!(actual <= 40_000_000);

    // Out of divider range
    assert_eq!(
        compute_spi_divider(100_000_000, 1_000_000, 1, 64),
        Err(SpiClockError::NoValidDivider)
    );
}

#[test]
fn mid_transfer_request_is_deferred_and_preserves_write_order() {
    let policy = SpiClockPolicy::Dynamic {
        min_div: 2,
        max_div: 256,
    };
    let mut guard = SpiClockGuard::new(policy, 80_000_000, 40_000_000).unwrap();
    let mut events: Vec<&'static str> = Vec::new();

    // Transfer 1 starts at 80 MHz / 2 = 40 MHz
    guard.begin_transfer();
    events.push("tx1_start");

    // Clock switch requested mid-packet -> must defer
    let status = guard.request_clock_change(100_000_000).unwrap();
    assert_eq!(status, ClockChangeStatus::Deferred);
    assert_eq!(guard.periph_clk_hz(), 80_000_000);
    assert_eq!(guard.divider(), 2);
    assert_eq!(
        guard.apply_pending(|_, _| true),
        Err(SpiClockError::TransferInFlight)
    );

    // Transfer 1 finishes cleanly on the old clock
    events.push("tx1_end");
    guard.end_transfer();

    // Now apply pending switch at the transfer boundary
    let applied = guard
        .apply_pending(|clk, div| {
            assert_eq!(clk, 100_000_000);
            assert_eq!(div, 3);
            events.push("clk_switched");
            true
        })
        .unwrap();
    assert_eq!(applied, Some((3, 33_333_333)));
    assert_eq!(guard.periph_clk_hz(), 100_000_000);
    assert_eq!(guard.divider(), 3);
    assert_eq!(guard.actual_hz(), 33_333_333);
    assert!(guard.actual_hz() <= guard.panel_max_hz());

    // Transfer 2 runs strictly after the clock switch
    guard.begin_transfer();
    events.push("tx2_start");
    guard.end_transfer();
    events.push("tx2_end");

    assert_eq!(
        events,
        vec![
            "tx1_start",
            "tx1_end",
            "clk_switched",
            "tx2_start",
            "tx2_end"
        ]
    );
}

#[test]
fn failed_switch_keeps_previous_clock_and_divider() {
    let policy = SpiClockPolicy::Dynamic {
        min_div: 2,
        max_div: 256,
    };
    let mut guard = SpiClockGuard::new(policy, 80_000_000, 40_000_000).unwrap();

    let status = guard.request_clock_change(120_000_000).unwrap();
    assert_eq!(
        status,
        ClockChangeStatus::Ready {
            divider: 3,
            actual_hz: 40_000_000,
        }
    );

    // Simulate hardware switch failure
    assert_eq!(
        guard.apply_pending(|_, _| false),
        Err(SpiClockError::SwitchFailed)
    );
    assert_eq!(guard.periph_clk_hz(), 80_000_000);
    assert_eq!(guard.divider(), 2);
    assert_eq!(guard.actual_hz(), 40_000_000);
    assert_eq!(guard.pending_clk_hz(), None);
}
