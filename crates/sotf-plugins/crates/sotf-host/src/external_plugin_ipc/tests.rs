use super::consts::{MAX_PLUGIN_IPC_MIDI_EVENTS, MAX_PLUGIN_IPC_PARAMETER_EVENTS};
use super::plugin_ipc_layout::PluginIpcLayout;
use super::plugin_ipc_state::PluginIpcState;
use super::secure_plugin_shared_memory::SecurePluginSharedMemory;
use super::PluginIpcParameterEvent;
use super::PluginIpcTailLength;
use crate::plugin::{MidiEvent, MidiMessage, ParameterEvent};
use crate::plugin::{Plugin, ProcessContext, TailLength};

use std::path::{Path, PathBuf};

use crate::parameters::{Parameter, ParameterId, ParameterValue};
use crate::plugin::{PluginInfo, PluginResult};

struct ScalePlugin {
    channels: usize,
    factor: f32,
}

impl Plugin for ScalePlugin {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("Scale", "0.1", "test")
    }

    fn input_channels(&self) -> usize {
        self.channels
    }

    fn output_channels(&self) -> usize {
        self.channels
    }

    fn parameters(&self) -> Vec<Parameter> {
        Vec::new()
    }

    fn set_parameter(&mut self, _: ParameterId, _: ParameterValue) -> PluginResult<()> {
        Ok(())
    }

    fn get_parameter(&self, _: &ParameterId) -> Option<ParameterValue> {
        None
    }

    fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<usize> {
        let samples = context.num_frames * self.channels;
        for idx in 0..samples {
            output[idx] = input[idx] * self.factor;
        }
        Ok(context.num_frames)
    }
}

#[test]
fn test_secure_plugin_shared_memory_roundtrip() {
    let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
    let mut shared = SecurePluginSharedMemory::create(layout).unwrap();
    assert_eq!(shared.layout(), layout);
    assert!(shared.path().exists());

    shared.publish_host_sequence(7);
    shared.publish_worker_sequence(6);
    assert_eq!(shared.host_sequence(), 7);
    assert_eq!(shared.worker_sequence(), 6);
    assert_eq!(shared.worker_latency_samples(), None);
    shared.publish_worker_latency_samples(384);
    assert_eq!(shared.worker_latency_samples(), Some(384));
    assert_eq!(shared.worker_tail_length(), PluginIpcTailLength::Unknown);
    for (tail, expected) in [
        (TailLength::Finite(0), PluginIpcTailLength::Finite(0)),
        (
            TailLength::Finite(8_192),
            PluginIpcTailLength::Finite(8_192),
        ),
        (
            TailLength::Finite(u64::from(u32::MAX - 1)),
            PluginIpcTailLength::Infinite,
        ),
        (TailLength::Infinite, PluginIpcTailLength::Infinite),
        (TailLength::Unknown, PluginIpcTailLength::Unknown),
    ] {
        shared.publish_worker_tail_length(tail);
        assert_eq!(shared.worker_tail_length(), expected);
    }

    let (input, output) = shared.audio_slices_mut();
    assert_eq!(input.len(), 256);
    assert_eq!(output.len(), 256);
    input[0] = 0.25;
    output[0] = -0.5;
    assert_eq!(input[0], 0.25);
    assert_eq!(output[0], -0.5);
}

#[test]
fn ipc_layout_preserves_fractional_native_plugin_clock() {
    for rate in [1_234.567_8_f64, 12_345.678, 48_000.0] {
        let layout = PluginIpcLayout::new(rate, 128, 2, 2).unwrap();
        let shared = SecurePluginSharedMemory::create(layout).unwrap();
        let worker = SecurePluginSharedMemory::open_existing(shared.path()).unwrap();
        assert_eq!(worker.layout().sample_rate.to_bits(), rate.to_bits());
    }
    for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(PluginIpcLayout::new(invalid, 128, 2, 2).is_err());
    }
}

#[test]
fn test_publish_host_block_clears_only_current_output_block() {
    let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
    let mut shared = SecurePluginSharedMemory::create(layout).unwrap();
    let input = vec![0.25, -0.5, 1.0, -1.0];

    {
        let (_input, output) = shared.audio_slices_mut();
        output.fill(9.0);
    }

    shared.publish_host_block(42, 2, &input).unwrap();

    let (_input, output) = shared.audio_slices_mut();
    assert_eq!(&output[..4], &[0.0, 0.0, 0.0, 0.0]);
    assert_eq!(output[4], 9.0);
    assert_eq!(output[output.len() - 1], 9.0);
}

#[test]
fn test_worker_processes_request_through_private_buffers() {
    let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
    let mut host_shared = SecurePluginSharedMemory::create(layout).unwrap();
    let mut worker_shared = SecurePluginSharedMemory::open_existing(host_shared.path()).unwrap();
    let input = vec![0.25, -0.5, 1.0, -1.0];
    let mut output = vec![0.0; input.len()];

    host_shared.publish_host_block(42, 2, &input).unwrap();
    assert_eq!(worker_shared.host_state(), PluginIpcState::HostReady);
    let request = worker_shared
        .take_worker_request()
        .unwrap()
        .expect("request should be ready");

    let mut plugin = ScalePlugin {
        channels: 2,
        factor: 2.0,
    };
    let mut input_scratch = vec![0.0; 128 * 2];
    let mut output_scratch = vec![0.0; 128 * 2];
    let frames = worker_shared
        .process_worker_request(
            &mut plugin,
            request,
            &mut input_scratch,
            &mut output_scratch,
            &ProcessContext::new(48_000, 2),
        )
        .unwrap();

    assert_eq!(frames, 2);
    assert_eq!(worker_shared.worker_state(), PluginIpcState::WorkerReady);
    assert_eq!(host_shared.copy_worker_output(&mut output).unwrap(), 2);
    assert_eq!(output, vec![0.5, -1.0, 2.0, -2.0]);
    assert_eq!(host_shared.worker_sequence(), 42);
}

#[test]
fn event_rings_preserve_offsets_values_and_reject_overflow() {
    let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
    let mut host = SecurePluginSharedMemory::create(layout).unwrap();
    let worker = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
    let midi = [
        MidiEvent::new(0, MidiMessage::note_on(1, 60, 100)),
        MidiEvent::new(63, MidiMessage::note_off(1, 60, 0)),
    ];
    let context = ProcessContext::new(48_000, 64).with_midi_events(&midi);
    let encoded = [
        PluginIpcParameterEvent {
            sample_offset: 7,
            parameter_index: 0,
            value_tag: 0,
            value_bits: 0.25_f32.to_bits(),
        },
        PluginIpcParameterEvent {
            sample_offset: 61,
            parameter_index: 1,
            value_tag: 2,
            value_bits: 1,
        },
    ];
    host.publish_host_block_with_events(9, 64, &[0.0; 64], &context, &encoded)
        .unwrap();

    let mut midi_out = Vec::with_capacity(MAX_PLUGIN_IPC_MIDI_EVENTS);
    worker.read_host_context(64, &mut midi_out).unwrap();
    assert_eq!(midi_out, midi);
    let parameters = [
        Parameter::new_float("gain", "Gain", 0.0, -1.0, 1.0),
        Parameter::new_bool("enabled", "Enabled", false),
    ];
    let mut parameter_out = Vec::<ParameterEvent>::with_capacity(MAX_PLUGIN_IPC_PARAMETER_EVENTS);
    worker
        .read_parameter_events(64, &parameters, &mut parameter_out)
        .unwrap();
    assert_eq!(parameter_out[0].sample_offset, 7);
    assert_eq!(parameter_out[0].parameter_id.as_str(), "gain");
    assert_eq!(parameter_out[0].value, ParameterValue::Float(0.25));
    assert_eq!(parameter_out[1].sample_offset, 61);
    assert_eq!(parameter_out[1].parameter_id.as_str(), "enabled");
    assert_eq!(parameter_out[1].value, ParameterValue::Bool(true));

    host.clear_block();
    let too_many_midi =
        vec![MidiEvent::new(0, MidiMessage::note_on(0, 60, 1)); MAX_PLUGIN_IPC_MIDI_EVENTS + 1];
    let overflow_context = ProcessContext::new(48_000, 64).with_midi_events(&too_many_midi);
    assert!(host
        .publish_host_block_with_events(10, 64, &[0.0; 64], &overflow_context, &[])
        .unwrap_err()
        .to_string()
        .contains("MIDI events"));

    let too_many_parameters =
        vec![PluginIpcParameterEvent::default(); MAX_PLUGIN_IPC_PARAMETER_EVENTS + 1];
    assert!(host
        .publish_host_block_with_events(
            11,
            64,
            &[0.0; 64],
            &ProcessContext::new(48_000, 64),
            &too_many_parameters
        )
        .unwrap_err()
        .to_string()
        .contains("parameter events"));
}

#[test]
fn test_open_existing_validates_header() {
    let layout = PluginIpcLayout::new(48_000, 64, 1, 2).unwrap();
    let shared = SecurePluginSharedMemory::create(layout).unwrap();
    let reopened = SecurePluginSharedMemory::open_existing(shared.path()).unwrap();
    assert_eq!(reopened.layout(), layout);
}

#[cfg(unix)]
#[test]
fn test_secure_plugin_shared_memory_uses_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
    let shared = SecurePluginSharedMemory::create(layout).unwrap();

    let file_mode = std::fs::metadata(shared.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);

    let parent_mode = std::fs::metadata(shared.path().parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o700);
}

#[cfg(unix)]
#[test]
fn test_open_existing_rejects_symlink() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!(
        "sotf-plugin-ipc-symlink-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();

    let target = root.join("target.shm");
    std::fs::write(&target, b"not a valid mapping").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = root.join("link.shm");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert!(SecurePluginSharedMemory::open_existing(&link).is_err());

    let _ = std::fs::remove_file(link);
    let _ = std::fs::remove_file(target);
    let _ = std::fs::remove_dir(root);
}

#[cfg(unix)]
#[test]
fn test_open_existing_closes_backing_file_descriptor() {
    let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
    let host = SecurePluginSharedMemory::create(layout).unwrap();
    let worker = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
    assert!(
        worker.file.is_none(),
        "worker mapping must drop backing file handle after mmap to prevent ftruncate SIGBUS attacks"
    );
}

fn temp_ipc_dir(tag: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!(
        "sotf-plugin-ipc-{tag}-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    root
}

#[test]
fn malformed_runtime_header_fields_are_rejected() {
    use std::sync::atomic::Ordering;

    let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
    let host = SecurePluginSharedMemory::create(layout).unwrap();
    let worker = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
    let mut output = vec![0.0; 64];
    let mut midi_scratch = Vec::with_capacity(MAX_PLUGIN_IPC_MIDI_EVENTS);
    let mut parameter_scratch = Vec::with_capacity(MAX_PLUGIN_IPC_PARAMETER_EVENTS);
    let parameters = [Parameter::new_float("gain", "Gain", 0.0, -1.0, 1.0)];

    // Peer-controlled frame counts must be rejected before indexing audio.
    worker
        .header()
        .processed_frames
        .store(u32::MAX, Ordering::Release);
    worker
        .header()
        .worker_state
        .store(PluginIpcState::WorkerReady as u32, Ordering::Release);
    assert!(host.copy_worker_output(&mut output).is_err());
    worker.header().processed_frames.store(0, Ordering::Release);

    host.header()
        .block_frames
        .store(u32::MAX, Ordering::Release);
    host.header().host_sequence.store(42, Ordering::Release);
    host.header()
        .host_state
        .store(PluginIpcState::HostReady as u32, Ordering::Release);
    assert!(worker.take_worker_request().is_err());
    host.header().block_frames.store(0, Ordering::Release);

    // Peer-controlled ring counts must be rejected before ring dereference.
    host.header()
        .midi_event_count
        .store(u32::MAX, Ordering::Release);
    assert!(worker.read_host_context(64, &mut midi_scratch).is_err());
    host.header().midi_event_count.store(0, Ordering::Release);

    host.header()
        .parameter_event_count
        .store(u32::MAX, Ordering::Release);
    assert!(worker
        .read_parameter_events(64, &parameters, &mut parameter_scratch)
        .is_err());
    host.header()
        .parameter_event_count
        .store(0, Ordering::Release);

    // Peer-controlled control lengths must be rejected before slicing.
    worker.header().control.state.store(2, Ordering::Release);
    worker
        .header()
        .control
        .worker_sequence
        .store(9, Ordering::Release);
    worker
        .header()
        .control
        .response_len
        .store(u32::MAX, Ordering::Release);
    assert!(host.take_control_response(9).is_err());

    host.header().control.state.store(1, Ordering::Release);
    host.header().control.sequence.store(9, Ordering::Release);
    host.header()
        .control
        .worker_sequence
        .store(0, Ordering::Release);
    host.header()
        .control
        .request_len
        .store(u32::MAX, Ordering::Release);
    assert!(worker.take_control_request().is_err());
}

#[test]
fn open_existing_rejects_truncated_mapping_and_oversized_layout() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering;

    let root = temp_ipc_dir("truncated");
    let path = root.join("audio-plugin-ipc.shm");
    let layout = PluginIpcLayout::new(48_000, 64, 1, 2).unwrap();
    let host = SecurePluginSharedMemory::create_at(&path, layout).unwrap();

    // File truncated below the header size.
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(8).unwrap();
    assert!(SecurePluginSharedMemory::open_existing(&path).is_err());
    drop(file);

    // File truncated below the layout-implied total size.
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(super::plugin_ipc_header::audio_base_offset() as u64)
        .unwrap();
    drop(file);
    assert!(SecurePluginSharedMemory::open_existing(&path).is_err());
    drop(host);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&root);

    // Header layout fields that overflow the total-size computation.
    let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
    let host = SecurePluginSharedMemory::create(layout).unwrap();
    let peer = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
    peer.header().max_frames.store(u32::MAX, Ordering::Release);
    assert!(SecurePluginSharedMemory::open_existing(host.path()).is_err());
    peer.header().max_frames.store(64, Ordering::Release);
    peer.header()
        .input_channels
        .store(u32::MAX, Ordering::Release);
    assert!(SecurePluginSharedMemory::open_existing(host.path()).is_err());
    let _ = std::fs::metadata(host.path()).unwrap().permissions().mode();
}

/// Build a mapping smaller than the control/parameter rings while keeping a
/// valid header. Construction bypasses `from_parts` on purpose: the runtime
/// readers must still fail with `Err`, never panic or dereference OOB.
fn undersized_shared(dir: &Path) -> SecurePluginSharedMemory {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("undersized.shm");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    file.set_len(4096).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    // SAFETY: file sized to the exact mapping length above.
    let mmap = unsafe {
        memmap2::MmapOptions::new()
            .len(4096)
            .map_mut(&file)
            .unwrap()
    };
    let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
    let input_offset = super::plugin_ipc_header::audio_base_offset();
    SecurePluginSharedMemory {
        path,
        session_dir: None,
        file: Some(file),
        mmap: Some(mmap),
        layout,
        input_offset,
        output_offset: input_offset + 256,
        remove_on_drop: false,
    }
}

#[test]
fn undersized_mapping_control_read_errors_not_panic() {
    use std::sync::atomic::Ordering;
    let root = temp_ipc_dir("undersized-control");
    let shared = undersized_shared(&root);
    shared.header().control.state.store(2, Ordering::Release);
    shared
        .header()
        .control
        .worker_sequence
        .store(9, Ordering::Release);
    shared
        .header()
        .control
        .response_len
        .store(16, Ordering::Release);
    assert!(shared.take_control_response(9).is_err());
    shared.header().control.state.store(1, Ordering::Release);
    shared.header().control.sequence.store(9, Ordering::Release);
    shared
        .header()
        .control
        .worker_sequence
        .store(0, Ordering::Release);
    shared
        .header()
        .control
        .request_len
        .store(16, Ordering::Release);
    assert!(shared.take_control_request().is_err());
    let _ = std::fs::remove_file(shared.path());
    let _ = std::fs::remove_dir(&root);
}

#[test]
fn undersized_mapping_parameter_ring_read_errors_not_ub() {
    use std::sync::atomic::Ordering;
    let root = temp_ipc_dir("undersized-ring");
    let shared = undersized_shared(&root);
    shared
        .header()
        .parameter_event_count
        .store(1, Ordering::Release);
    let parameters = [Parameter::new_float("gain", "Gain", 0.0, -1.0, 1.0)];
    let mut scratch = Vec::with_capacity(MAX_PLUGIN_IPC_PARAMETER_EVENTS);
    assert!(shared
        .read_parameter_events(64, &parameters, &mut scratch)
        .is_err());
    let _ = std::fs::remove_file(shared.path());
    let _ = std::fs::remove_dir(&root);
}

#[test]
fn header_from_raw_rejects_truncated_and_misaligned() {
    use super::plugin_ipc_header::header_from_raw;
    let align = std::mem::align_of::<super::PluginIpcHeader>();
    let mut backing = vec![0u8; std::mem::size_of::<super::PluginIpcHeader>() + 2 * align];
    let base = backing.as_mut_ptr();
    // Truncated: fewer than header-size bytes.
    assert!(header_from_raw(base, std::mem::size_of::<super::PluginIpcHeader>() - 1,).is_err());
    // Misaligned: same length, pointer shifted off the header alignment.
    let shift = (align - (base as usize % align)) % align + 8;
    assert!(header_from_raw(unsafe { base.add(shift) }, backing.len()).is_err());
    // Aligned pointer at a header-aligned offset is accepted.
    let aligned_shift = (align - (base as usize % align)) % align;
    assert!(header_from_raw(
        unsafe { base.add(aligned_shift) },
        backing.len() - aligned_shift,
    )
    .is_ok());
}

#[test]
fn from_parts_rejects_wrapping_layout_without_panic() {
    let root = temp_ipc_dir("wrapping-layout");
    let mut shared = undersized_shared(&root);
    let mmap = shared.mmap.take().unwrap();
    let huge = PluginIpcLayout {
        sample_rate: 48_000.0,
        max_frames: u32::MAX,
        input_channels: u32::MAX,
        output_channels: u32::MAX,
    };
    assert!(SecurePluginSharedMemory::from_parts(
        root.join("wrapping.shm"),
        None,
        None,
        mmap,
        huge,
        false,
    )
    .is_err());
    let _ = std::fs::remove_dir(&root);
}
