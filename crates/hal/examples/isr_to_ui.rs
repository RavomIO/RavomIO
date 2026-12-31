//! Minimal host-simulation example of bounded ISR-to-UI event delivery.
//!
//! Run with:
//! `cargo run -p ravomio-hal --example isr_to_ui`

use ravomio_hal::isr_queue::{BoundedIsrQueue, IsrEvent, IsrEventKind};

fn main() {
    let mut queue: BoundedIsrQueue<4> = BoundedIsrQueue::new();
    let mut ui_buttons: u32 = 0;

    // Host simulation: burst input arrives while the UI task is paused.
    for i in 0..20u64 {
        queue.push_from_isr(IsrEvent {
            timestamp_us: 1_000 + i * 50,
            kind: IsrEventKind::PointerMove {
                x: i as i16,
                y: (i * 2) as i16,
            },
        });
    }
    let edges = [
        (0u8, true),
        (1u8, true),
        (0u8, false),
        (2u8, true),
        (1u8, false),
    ];
    for (idx, (button, pressed)) in edges.into_iter().enumerate() {
        queue.push_from_isr(IsrEvent {
            timestamp_us: 2_000 + idx as u64 * 100,
            kind: IsrEventKind::ButtonEdge { button, pressed },
        });
    }

    let stats_before_drain = queue.stats();
    while let Some(ev) = queue.pop_edge() {
        if let IsrEventKind::ButtonEdge { button, pressed } = ev.kind {
            if pressed {
                ui_buttons |= 1 << button;
            } else {
                ui_buttons &= !(1 << button);
            }
        }
    }
    let latest_pointer = queue.take_latest_pointer();
    if queue.stats().needs_button_resync {
        ui_buttons = queue.ack_button_resync();
    }

    println!(
        "[host-sim] peak_len={} dropped_edges={} coalesced_continuous={} needs_resync={} latest_pointer={:?} ui_buttons=0b{:03b}",
        stats_before_drain.peak_len,
        stats_before_drain.dropped_edges,
        stats_before_drain.coalesced_continuous,
        stats_before_drain.needs_button_resync,
        latest_pointer,
        ui_buttons,
    );
}
