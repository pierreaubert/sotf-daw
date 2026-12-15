use super::super::{AudioEngineState, ThreadEvent};
use arc_swap::ArcSwap;
use std::sync::Arc;

/// Handle a thread event by dispatching it through the thread-event visitor.
pub(super) fn handle_thread_event(event: ThreadEvent, state: &Arc<ArcSwap<AudioEngineState>>) {
    super::thread_event_visitor::update_state_with_event(event, state);
}

mod tests {
    use super::super::super::{AudioEngineState, PlaybackState, ThreadEvent};
    use super::handle_thread_event;
    use arc_swap::ArcSwap;
    use std::sync::Arc;

    #[test]
    fn handle_thread_event_all_variants_update_state() {
        let state = Arc::new(ArcSwap::from_pointee(AudioEngineState {
            playback_state: PlaybackState::Playing,
            sample_rate: 48_000,
            plugin_latency_samples: 0,
            position: 10.0,
            ..AudioEngineState::default()
        }));

        handle_thread_event(ThreadEvent::DecoderEndOfStream, &state);
        assert_eq!(state.load().playback_state, PlaybackState::Playing);

        let source = crate::decoder::AudioSource::File(std::path::PathBuf::from("/gapless.wav"));
        handle_thread_event(ThreadEvent::DecoderGaplessTransition(source), &state);
        assert_eq!(
            state.load().current_file,
            Some(std::path::PathBuf::from("/gapless.wav"))
        );
        assert_eq!(state.load().position, 0.0);

        handle_thread_event(
            ThreadEvent::PlaybackOutputChanged {
                incident: None,
                generation: 1,
                channels: 6,
                device: None,
                access: crate::OutputAccessStatus::Shared,
            },
            &state,
        );
        assert_eq!(state.load().playback_channels, 6);
        assert_eq!(state.load().num_channels, 2);

        handle_thread_event(
            ThreadEvent::PlaybackOutputChanged {
                incident: None,
                generation: 1,
                channels: 2,
                device: Some("Test Device".to_string()),
                access: crate::OutputAccessStatus::Shared,
            },
            &state,
        );
        assert_eq!(
            state.load().playback_output_device.as_deref(),
            Some("Test Device")
        );

        handle_thread_event(
            ThreadEvent::PlaybackOutputChanged {
                incident: None,
                generation: 1,
                channels: 2,
                device: None,
                access: crate::OutputAccessStatus::ExclusiveActive,
            },
            &state,
        );
        assert_eq!(
            state.load().output_access_status,
            crate::OutputAccessStatus::ExclusiveActive
        );

        handle_thread_event(
            ThreadEvent::PlaybackStats {
                output_generation: state.load().playback_output_generation,
                callback_count: 1,
                buffer_fill_percent: 50,
                stream_error_count: 2,
                frames_received: 100,
                frames_written: 99,
                frames_dropped: 1,
                effective_sample_rate: 48_000,
                epoch: 0,
            },
            &state,
        );
        let s = state.load();
        assert_eq!(s.playback_callback_count, 1);
        assert_eq!(s.playback_buffer_fill_percent, 50);
        assert_eq!(s.playback_stream_error_count, 2);
        assert_eq!(s.playback_frames_received, 100);
        assert_eq!(s.playback_frames_written, 99);
        assert_eq!(s.playback_frames_dropped, 1);
        assert_eq!(s.playback_effective_sample_rate, 48_000);
        drop(s);

        handle_thread_event(
            ThreadEvent::PlaybackOutputMeter {
                peak_linear: 0.75,
                clipping_detected: true,
                epoch: 0,
            },
            &state,
        );
        let s = state.load();
        assert_eq!(s.output_peak_linear, 0.75);
        assert!(s.output_clipping_detected);
        assert_eq!(s.playback_peak_max_linear, 0.75);
        drop(s);

        handle_thread_event(
            ThreadEvent::PlaybackOutputMeter {
                peak_linear: 0.30,
                clipping_detected: false,
                epoch: 0,
            },
            &state,
        );
        let s = state.load();
        assert_eq!(s.output_peak_linear, 0.30);
        assert_eq!(s.playback_peak_max_linear, 0.75);
        drop(s);

        handle_thread_event(
            ThreadEvent::PlaybackDrained {
                epoch: 0,
                epoch_peak_max: 0.75,
                flush_gen: 0,
            },
            &state,
        );
        assert_eq!(state.load().playback_state, PlaybackState::Stopped);
        assert_eq!(state.load().playback_peak_max_linear, 0.75);

        handle_thread_event(
            ThreadEvent::PlaybackOutputMeter {
                peak_linear: 0.90,
                clipping_detected: true,
                epoch: 0,
            },
            &state,
        );
        let s = state.load();
        assert_eq!(s.output_peak_linear, 0.0);
        assert!(!s.output_clipping_detected);
        assert_eq!(s.playback_peak_max_linear, 0.75);
        drop(s);

        state.store(Arc::new(AudioEngineState {
            playback_state: PlaybackState::Playing,
            ..AudioEngineState::default()
        }));

        handle_thread_event(ThreadEvent::DecoderError("decode fail".to_string()), &state);
        let s = state.load();
        assert_eq!(s.playback_state, PlaybackState::Stopped);
        assert_eq!(s.last_error.as_deref(), Some("decode fail"));
        drop(s);

        let metadata = crate::StreamMetadata {
            stream_title: Some("Title".to_string()),
            stream_url: None,
            content_type: Some("audio/mpeg".to_string()),
            bitrate_kbps: Some(320),
        };
        handle_thread_event(
            ThreadEvent::StreamMetadataChanged(Some(metadata.clone())),
            &state,
        );
        assert_eq!(state.load().stream_metadata, Some(metadata));

        handle_thread_event(ThreadEvent::PlaybackUnderrun(42), &state);
        assert_eq!(state.load().underruns, 42);

        state.store(Arc::new(AudioEngineState {
            playback_state: PlaybackState::Playing,
            ..AudioEngineState::default()
        }));
        handle_thread_event(ThreadEvent::ProcessingError("fatal".to_string()), &state);
        let s = state.load();
        assert_eq!(s.playback_state, PlaybackState::Stopped);
        assert_eq!(s.last_error.as_deref(), Some("fatal"));
        drop(s);

        state.store(Arc::new(AudioEngineState {
            playback_state: PlaybackState::Playing,
            ..AudioEngineState::default()
        }));
        handle_thread_event(ThreadEvent::ProcessingWarning("warn".to_string()), &state);
        let s = state.load();
        assert_eq!(s.playback_state, PlaybackState::Playing);
        assert_eq!(s.last_error.as_deref(), Some("warn"));
        drop(s);

        state.store(Arc::new(AudioEngineState {
            playback_state: PlaybackState::Playing,
            ..AudioEngineState::default()
        }));
        handle_thread_event(ThreadEvent::ThreadPanic("worker".to_string()), &state);
        let s = state.load();
        assert_eq!(s.playback_state, PlaybackState::Stopped);
        assert_eq!(s.last_error.as_deref(), Some("Thread panicked: worker"));
        drop(s);

        state.store(Arc::new(AudioEngineState {
            playback_state: PlaybackState::Playing,
            sample_rate: 48_000,
            plugin_latency_samples: 4_800,
            latency_compensation_enabled: true,
            position: 0.0,
            ..AudioEngineState::default()
        }));
        handle_thread_event(ThreadEvent::PositionUpdate(5.0), &state);
        assert!((state.load().position - 4.9).abs() < 1e-9);

        state.store(Arc::new(AudioEngineState {
            playback_state: PlaybackState::Playing,
            sample_rate: 48_000,
            plugin_latency_samples: 0,
            latency_compensation_enabled: true,
            position: 10.0,
            ..AudioEngineState::default()
        }));
        handle_thread_event(ThreadEvent::PluginLatencyUpdate(4_800), &state);
        let s = state.load();
        assert_eq!(s.plugin_latency_samples, 4_800);
        assert!((s.position - 9.9).abs() < 1e-9);
        drop(s);

        state.store(Arc::new(AudioEngineState {
            seeking: true,
            ..AudioEngineState::default()
        }));
        handle_thread_event(ThreadEvent::SeekComplete, &state);
        assert!(!state.load().seeking);

        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            let status = crate::IsolatedExternalPluginWorkerStatus {
                plugin_index: 0,
                node_id: 1,
                plugin_instance_id: None,
                event: Some(crate::IsolatedExternalPluginWorkerEvent::Started { pid: 123 }),
                error: None,
                worker_start_count: 1,
                worker_exit_count: 0,
                worker_launch_failure_count: 0,
                worker_quarantined: false,
                worker_quarantine_reason: None,
                block_timeout_count: 0,
                block_worker_failure_count: 0,
                block_wrong_sequence_count: 0,
                sandbox_status: crate::IsolatedExternalPluginSandboxStatus::Enforced,
                sandbox_backend: crate::IsolatedExternalPluginSandboxBackend::MacosProcessIsolation,
                sandbox_reason: None,
            };
            handle_thread_event(
                ThreadEvent::IsolatedExternalPluginWorkerStatuses(vec![status.clone()]),
                &state,
            );
            assert_eq!(
                state.load().isolated_external_plugin_worker_statuses,
                vec![status]
            );
        }
    }

    #[test]
    fn poisoned_death_text_survives_drained_accept_and_warning() {
        let state = Arc::new(ArcSwap::from_pointee(AudioEngineState {
            playback_state: PlaybackState::Stopped,
            playback_epoch: 7,
            flushes_sent: 3,
            playback_peak_max_linear: 0.5,
            last_error: Some("worker dead (decoder): panicked".to_string()),
            worker_death_poisoned: true,
            peak_record_complete: false,
            ..AudioEngineState::default()
        }));
        handle_thread_event(
            ThreadEvent::PlaybackDrained {
                epoch: 7,
                epoch_peak_max: 0.7,
                flush_gen: 3,
            },
            &state,
        );
        let s = state.load();
        assert_eq!(s.playback_peak_max_linear, 0.7);
        assert_eq!(
            s.last_error.as_deref(),
            Some("worker dead (decoder): panicked")
        );
        assert!(s.worker_death_poisoned);
        drop(s);
        handle_thread_event(ThreadEvent::ProcessingWarning("w".to_string()), &state);
        assert_eq!(
            state.load().last_error.as_deref(),
            Some("worker dead (decoder): panicked")
        );

        let live = Arc::new(ArcSwap::from_pointee(AudioEngineState {
            playback_state: PlaybackState::Playing,
            playback_epoch: 7,
            flushes_sent: 3,
            playback_peak_max_linear: 0.5,
            last_error: Some("stale".to_string()),
            ..AudioEngineState::default()
        }));
        handle_thread_event(
            ThreadEvent::PlaybackDrained {
                epoch: 7,
                epoch_peak_max: 0.7,
                flush_gen: 3,
            },
            &live,
        );
        assert_eq!(live.load().last_error.as_deref(), Some("stale"));
        assert_eq!(live.load().playback_peak_max_linear, 0.7);
        handle_thread_event(ThreadEvent::ProcessingWarning("w".to_string()), &live);
        assert_eq!(live.load().last_error.as_deref(), Some("w"));
    }
}
