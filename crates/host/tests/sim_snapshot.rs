use ravomio_host::OsPal;
use ravomio_host::snapshot::{SNAPSHOT_FORMAT_VERSION, SimSnapshot, SnapshotError, SnapshotState};
use ravomio_ui::pal::{AgentContext, AgentState, GestureDirection, GestureKind, InputTracker, Pal, PalEvent, VoiceIntent};

#[derive(Debug, Clone, PartialEq, Eq)]
struct DemoModel {
    value: i32,
    confirms: u32,
    last_ms: u32,
    agent_state: AgentState,
}

impl SnapshotState for DemoModel {
    fn encode_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(13);
        out.extend_from_slice(&self.value.to_le_bytes());
        out.extend_from_slice(&self.confirms.to_le_bytes());
        out.extend_from_slice(&self.last_ms.to_le_bytes());
        out.push(match self.agent_state {
            AgentState::Idle => 0,
            AgentState::Listening => 1,
            AgentState::Thinking => 2,
            AgentState::Speaking => 3,
        });
        out
    }

    fn decode_state(bytes: &[u8]) -> Result<Self, SnapshotError> {
        if bytes.len() != 13 {
            return Err(SnapshotError::InvalidState(format!(
                "expected 13 bytes, got {}",
                bytes.len()
            )));
        }
        let value = i32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let confirms = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let last_ms = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let agent_state = match bytes[12] {
            0 => AgentState::Idle,
            1 => AgentState::Listening,
            2 => AgentState::Thinking,
            3 => AgentState::Speaking,
            other => {
                return Err(SnapshotError::InvalidState(format!(
                    "invalid agent state tag {other}"
                )));
            }
        };
        Ok(Self {
            value,
            confirms,
            last_ms,
            agent_state,
        })
    }
}

fn step_frame(pal: &mut OsPal, tracker: &mut InputTracker, model: &mut DemoModel) -> DemoModel {
    let input = tracker.poll_frame(pal).unwrap();
    model.value = model.value.saturating_add(input.adjust_delta);
    if input.ui.confirm {
        model.confirms = model.confirms.saturating_add(1);
    }
    if let Some(AgentContext::StateChanged(st)) = input.agent_context {
        model.agent_state = st;
    }
    model.last_ms = pal.now_ms();
    model.clone()
}

#[test]
fn mid_run_snapshot_restore_matches_uninterrupted_frames() {
    let project_id = "demo-sim";
    let mut direct_pal = OsPal::new_virtual(128, 64, 100);
    let mut direct_tracker = InputTracker::new();
    let mut direct_model = DemoModel {
        value: 10,
        confirms: 0,
        last_ms: 0,
        agent_state: AgentState::Idle,
    };

    // Frame 1: initial input
    direct_pal.push_event(PalEvent::Adjust(5));
    direct_pal.push_event(PalEvent::AgentContext(AgentContext::StateChanged(
        AgentState::Listening,
    )));
    step_frame(&mut direct_pal, &mut direct_tracker, &mut direct_model);

    // Advance clock and queue unconsumed inputs before checkpointing.
    direct_pal.advance_ms(32);
    direct_pal.push_event(PalEvent::Adjust(7));
    direct_pal.push_event(PalEvent::Confirm);
    direct_pal.push_event(PalEvent::VoiceIntent {
        intent: VoiceIntent::Adjust(-2),
        confidence: 92,
    });
    direct_pal.push_event(PalEvent::Gesture(GestureKind::Swipe(GestureDirection::Right)));

    // Capture checkpoint in the middle of the run.
    let bytes = SimSnapshot::capture(project_id, &direct_pal, direct_model.clone()).encode();

    // Continue uninterrupted run for 3 frames.
    let mut direct_frames = Vec::new();
    direct_frames.push(step_frame(&mut direct_pal, &mut direct_tracker, &mut direct_model));
    direct_pal.advance_ms(16);
    direct_pal.push_event(PalEvent::Adjust(3));
    direct_frames.push(step_frame(&mut direct_pal, &mut direct_tracker, &mut direct_model));
    direct_pal.advance_ms(16);
    direct_pal.push_event(PalEvent::Confirm);
    direct_frames.push(step_frame(&mut direct_pal, &mut direct_tracker, &mut direct_model));

    // Restore checkpoint into a fresh session and run the exact same subsequent frames.
    let mut restored_pal = OsPal::new_virtual(64, 32, 0);
    let mut restored_tracker = InputTracker::new();
    let mut restored_model = DemoModel {
        value: -999,
        confirms: 999,
        last_ms: 999,
        agent_state: AgentState::Idle,
    };
    SimSnapshot::restore_into(&bytes, project_id, &mut restored_pal, &mut restored_model).unwrap();

    let mut restored_frames = Vec::new();
    restored_frames.push(step_frame(
        &mut restored_pal,
        &mut restored_tracker,
        &mut restored_model,
    ));
    restored_pal.advance_ms(16);
    restored_pal.push_event(PalEvent::Adjust(3));
    restored_frames.push(step_frame(
        &mut restored_pal,
        &mut restored_tracker,
        &mut restored_model,
    ));
    restored_pal.advance_ms(16);
    restored_pal.push_event(PalEvent::Confirm);
    restored_frames.push(step_frame(
        &mut restored_pal,
        &mut restored_tracker,
        &mut restored_model,
    ));

    assert_eq!(restored_frames, direct_frames);
    assert_eq!(restored_pal.framebuffer().width(), 128);
    assert_eq!(restored_pal.framebuffer().height(), 64);
}

#[test]
fn incompatible_version_or_project_rejected_without_corrupting_session() {
    let mut source_pal = OsPal::new_virtual(128, 64, 500);
    source_pal.push_event(PalEvent::Confirm);
    let source_model = DemoModel {
        value: 42,
        confirms: 3,
        last_ms: 500,
        agent_state: AgentState::Thinking,
    };
    let bytes = SimSnapshot::capture("proj-a", &source_pal, source_model).encode();

    // Live session that must remain untouched on failed restore.
    let mut live_pal = OsPal::new_virtual(240, 135, 1234);
    live_pal.push_event(PalEvent::FocusNext);
    let mut live_model = DemoModel {
        value: 7,
        confirms: 1,
        last_ms: 1234,
        agent_state: AgentState::Idle,
    };

    // 1. Project ID mismatch
    let err = SimSnapshot::restore_into(&bytes, "proj-b", &mut live_pal, &mut live_model)
        .expect_err("project mismatch must fail");
    assert!(matches!(err, SnapshotError::ProjectMismatch { .. }));
    assert_eq!(live_pal.now_ms(), 1234);
    assert_eq!(live_pal.framebuffer().width(), 240);
    assert_eq!(live_pal.pending_events(), vec![PalEvent::FocusNext]);
    assert_eq!(live_model.value, 7);

    // 2. Unsupported format version
    let mut bad_version = bytes.clone();
    bad_version[8..12].copy_from_slice(&(SNAPSHOT_FORMAT_VERSION + 1).to_le_bytes());
    let err = SimSnapshot::restore_into(&bad_version, "proj-a", &mut live_pal, &mut live_model)
        .expect_err("unsupported version must fail");
    assert!(matches!(err, SnapshotError::UnsupportedVersion { .. }));
    assert_eq!(live_pal.now_ms(), 1234);
    assert_eq!(live_pal.pending_events(), vec![PalEvent::FocusNext]);
    assert_eq!(live_model.value, 7);

    // 3. Truncated payload
    let err = SimSnapshot::restore_into(&bytes[..10], "proj-a", &mut live_pal, &mut live_model)
        .expect_err("truncated payload must fail");
    assert!(matches!(err, SnapshotError::Truncated));
    assert_eq!(live_pal.now_ms(), 1234);
    assert_eq!(live_model.value, 7);
}
