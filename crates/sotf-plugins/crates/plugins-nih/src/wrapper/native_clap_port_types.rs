//! Compare the two CLAP audio-port extensions through their real C callbacks.

use clap_sys::ext::audio_ports::{
    CLAP_EXT_AUDIO_PORTS, clap_audio_port_info, clap_plugin_audio_ports,
};
use clap_sys::ext::audio_ports_config::{
    CLAP_EXT_AUDIO_PORTS_CONFIG, clap_audio_ports_config, clap_plugin_audio_ports_config,
};
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
use nih_plug::prelude::{ClapPlugin, Plugin};
use std::ffi::{CStr, c_char, c_void};

unsafe extern "C" fn no_extension(_: *const clap_host, _: *const c_char) -> *const c_void {
    std::ptr::null()
}

unsafe extern "C" fn no_request(_: *const clap_host) {}

#[cfg(feature = "crossover")]
unsafe fn crossover_set_param(plugin: *const clap_plugin, name: &str, value: f64) {
    use clap_sys::events::{
        CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_PARAM_VALUE, clap_event_header,
        clap_event_param_value, clap_input_events,
    };
    use clap_sys::ext::params::{CLAP_EXT_PARAMS, clap_plugin_params};
    unsafe extern "C" fn count(_: *const clap_input_events) -> u32 {
        1
    }
    unsafe extern "C" fn get(list: *const clap_input_events, _: u32) -> *const clap_event_header {
        unsafe { (*list).ctx.cast::<clap_event_param_value>().cast() }
    }
    let id = name.bytes().fold(0_u32, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u32::from(byte))
    }) & !(1 << 31);
    let mut event = clap_event_param_value {
        header: clap_event_header {
            size: std::mem::size_of::<clap_event_param_value>() as u32,
            time: 0,
            space_id: CLAP_CORE_EVENT_SPACE_ID,
            type_: CLAP_EVENT_PARAM_VALUE,
            flags: 0,
        },
        param_id: id,
        cookie: std::ptr::null_mut(),
        note_id: -1,
        port_index: -1,
        channel: -1,
        key: -1,
        value,
    };
    let events = clap_input_events {
        ctx: (&mut event as *mut clap_event_param_value).cast(),
        size: Some(count),
        get: Some(get),
    };
    let params = unsafe {
        ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_PARAMS.as_ptr())
            .cast::<clap_plugin_params>()
    };
    unsafe { ((*params).flush.unwrap())(plugin, &events, std::ptr::null()) };
}

fn test_host() -> Box<clap_host> {
    Box::new(clap_host {
        clap_version: clap_sys::version::CLAP_VERSION,
        host_data: std::ptr::null_mut(),
        name: c"SOTF port type test".as_ptr(),
        vendor: c"SOTF".as_ptr(),
        url: c"".as_ptr(),
        version: c"1".as_ptr(),
        get_extension: Some(no_extension),
        request_restart: Some(no_request),
        request_process: Some(no_request),
        request_callback: Some(no_request),
    })
}

fn assert_port_types<P: Plugin + ClapPlugin>(
    cases: &[(u32, u32, u32, Option<&[u8]>, Option<&[u8]>)],
) {
    let host = test_host();
    // SAFETY: the host and wrapper live through all synchronous CLAP callbacks.
    let wrapper = unsafe { nih_plug::wrapper::clap::Wrapper::<P>::new(&*host) };
    let plugin: *const clap_plugin = wrapper.clap_plugin.as_ptr();
    // SAFETY: extension pointers and selected layouts belong to the live wrapper.
    unsafe {
        assert!(((*plugin).init.unwrap())(plugin));
        let configs =
            ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
        let ports = ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS.as_ptr())
            .cast::<clap_plugin_audio_ports>();
        assert!(!configs.is_null() && !ports.is_null());

        for &(index, input_channels, output_channels, input_type, output_type) in cases {
            let mut config: clap_audio_ports_config = std::mem::zeroed();
            assert!(((*configs).get.unwrap())(plugin, index, &mut config));
            assert_eq!(config.main_input_channel_count, input_channels);
            assert_eq!(config.main_output_channel_count, output_channels);
            let port_type =
                |ptr: *const c_char| (!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_bytes());
            assert_eq!(port_type(config.main_input_port_type), input_type);
            assert_eq!(port_type(config.main_output_port_type), output_type);
            assert!(((*configs).select.unwrap())(plugin, config.id));

            let mut input: clap_audio_port_info = std::mem::zeroed();
            let mut output: clap_audio_port_info = std::mem::zeroed();
            assert!(((*ports).get.unwrap())(plugin, 0, true, &mut input));
            assert!(((*ports).get.unwrap())(plugin, 0, false, &mut output));
            assert_eq!(input.channel_count, input_channels);
            assert_eq!(output.channel_count, output_channels);
            assert_eq!(port_type(input.port_type), input_type);
            assert_eq!(port_type(output.port_type), output_type);
            if input_channels == output_channels {
                assert_eq!(input.in_place_pair, output.id);
                assert_eq!(output.in_place_pair, input.id);
            }
        }
    }
}

#[cfg(feature = "eq")]
#[test]
fn eq_stereo_and_quad_report_consistent_port_types() {
    assert_port_types::<crate::plugin::SotfEQ>(&[
        (0, 2, 2, Some(b"stereo"), Some(b"stereo")),
        (2, 4, 4, Some(b"surround"), Some(b"surround")),
    ]);
}

#[cfg(feature = "crossover")]
#[test]
fn crossover_stereo_and_quad_report_consistent_port_types() {
    assert_eq!(
        <crate::plugin::SotfCrossover as ClapPlugin>::clap_surround_channel_map(8, true, 0),
        <crate::plugin::SotfCrossover as ClapPlugin>::clap_surround_channel_map(8, false, 0),
    );
    assert!(
        <crate::plugin::SotfCrossover as ClapPlugin>::clap_surround_channel_map(9, false, 0)
            .is_none()
    );
    assert_port_types::<crate::plugin::SotfCrossover>(&[
        (0, 2, 2, Some(b"stereo"), Some(b"stereo")),
        (8, 4, 4, Some(b"surround"), Some(b"surround")),
        (9, 4, 8, Some(b"surround"), None),
    ]);
}

#[cfg(feature = "crossover")]
#[test]
fn fresh_crossover_clap_configurations_activate_and_restore_is_authoritative() {
    use crate::plugin::SotfCrossover;
    for selected in 0..4 {
        let host = test_host();
        let wrapper = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
        let plugin = wrapper.clap_plugin.as_ptr();
        unsafe {
            assert!(((*plugin).init.unwrap())(plugin));
            let configs =
                ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                    .cast::<clap_plugin_audio_ports_config>();
            assert!(((*configs).select.unwrap())(plugin, selected));
            assert!(
                ((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128),
                "configuration {selected}"
            );
            assert!(!((*configs).select.unwrap())(plugin, (selected + 1) % 4));
            ((*plugin).deactivate.unwrap())(plugin);
            assert!(((*configs).select.unwrap())(plugin, selected));
            assert!(((*configs).select.unwrap())(plugin, (selected + 1) % 4));
            assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
            ((*plugin).deactivate.unwrap())(plugin);
        }
    }
    let host = test_host();
    let wrapper = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
    let plugin = wrapper.clap_plugin.as_ptr();
    unsafe {
        assert!(((*plugin).init.unwrap())(plugin));
        let configs =
            ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
        for selected in [1, 3, 2] {
            assert!(((*configs).select.unwrap())(plugin, selected));
        }
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        ((*plugin).deactivate.unwrap())(plugin);
    }
    let host = test_host();
    let wrapper = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
    let plugin = wrapper.clap_plugin.as_ptr();
    unsafe {
        assert!(((*plugin).init.unwrap())(plugin));
        crossover_set_param(plugin, "mode", 0.0);
        crossover_set_param(plugin, "topology", 1.0);
        let configs =
            ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
        assert!(((*configs).select.unwrap())(plugin, 1));
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        ((*plugin).deactivate.unwrap())(plugin);
    }
    let host = test_host();
    let wrapper = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
    let plugin = wrapper.clap_plugin.as_ptr();
    unsafe {
        assert!(((*plugin).init.unwrap())(plugin));
        let mut restored = wrapper.get_state_object();
        assert!(wrapper.set_state_inner(&mut restored, false));
        let configs =
            ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
        assert!(!((*configs).select.unwrap())(plugin, 1));
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        ((*plugin).deactivate.unwrap())(plugin);
    }

    let host = test_host();
    let wrapper = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
    let plugin = wrapper.clap_plugin.as_ptr();
    unsafe {
        assert!(((*plugin).init.unwrap())(plugin));
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        ((*plugin).deactivate.unwrap())(plugin);
        crossover_set_param(plugin, "mode", 2.0);
        crossover_set_param(plugin, "band_count", 1.0);
        let configs =
            ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
        assert!(((*configs).select.unwrap())(plugin, 2));
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        ((*plugin).deactivate.unwrap())(plugin);
    }
}

#[cfg(feature = "crossover")]
#[test]
fn crossover_selection_notifies_host_of_changed_parameter_values() {
    use clap_sys::ext::params::{CLAP_EXT_PARAMS, CLAP_PARAM_RESCAN_VALUES, clap_host_params};
    use std::sync::atomic::{AtomicUsize, Ordering};
    unsafe extern "C" fn rescan(host: *const clap_host, flags: u32) {
        if flags & CLAP_PARAM_RESCAN_VALUES != 0 {
            unsafe { &*(*host).host_data.cast::<AtomicUsize>() }.fetch_add(1, Ordering::Relaxed);
        }
    }
    static PARAMS: clap_host_params = clap_host_params {
        rescan: Some(rescan),
        clear: None,
        request_flush: None,
    };
    unsafe extern "C" fn extension(_: *const clap_host, id: *const c_char) -> *const c_void {
        if unsafe { CStr::from_ptr(id) } == CLAP_EXT_PARAMS {
            (&PARAMS as *const clap_host_params).cast()
        } else {
            std::ptr::null()
        }
    }
    let counter = AtomicUsize::new(0);
    let mut host = test_host();
    host.host_data = (&counter as *const AtomicUsize).cast_mut().cast();
    host.get_extension = Some(extension);
    let wrapper =
        unsafe { nih_plug::wrapper::clap::Wrapper::<crate::plugin::SotfCrossover>::new(&*host) };
    let plugin = wrapper.clap_plugin.as_ptr();
    unsafe {
        assert!(((*plugin).init.unwrap())(plugin));
        let configs =
            ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
        assert!(((*configs).select.unwrap())(plugin, 1));
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        assert!(((*configs).select.unwrap())(plugin, 1));
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }
}

#[cfg(feature = "crossover")]
#[test]
fn rejected_active_crossover_selection_preserves_filter_history() {
    use crate::plugin::SotfCrossover;
    use clap_sys::audio_buffer::clap_audio_buffer;
    use clap_sys::process::{CLAP_PROCESS_ERROR, clap_process};
    let host = test_host();
    let left = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
    let right = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
    let plugins = [left.clap_plugin.as_ptr(), right.clap_plugin.as_ptr()];
    unsafe fn render(plugin: *const clap_plugin, impulse: bool) -> Vec<f32> {
        let mut input = [vec![0.0_f32; 128], vec![0.0_f32; 128]];
        if impulse {
            input[0][0] = 1.0;
            input[1][0] = 0.5;
        }
        let mut output = [
            vec![0.0_f32; 128],
            vec![0.0_f32; 128],
            vec![0.0_f32; 128],
            vec![0.0_f32; 128],
        ];
        let mut in_ptrs = input.each_mut().map(|x| x.as_mut_ptr());
        let mut out_ptrs = output.each_mut().map(|x| x.as_mut_ptr());
        let input_bus = clap_audio_buffer {
            data32: in_ptrs.as_mut_ptr(),
            data64: std::ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let mut output_bus = clap_audio_buffer {
            data32: out_ptrs.as_mut_ptr(),
            data64: std::ptr::null_mut(),
            channel_count: 4,
            latency: 0,
            constant_mask: 0,
        };
        let process = clap_process {
            steady_time: -1,
            frames_count: 128,
            transport: std::ptr::null(),
            audio_inputs: &input_bus,
            audio_outputs: &mut output_bus,
            audio_inputs_count: 1,
            audio_outputs_count: 1,
            in_events: std::ptr::null(),
            out_events: std::ptr::null(),
        };
        assert_ne!(
            unsafe { ((*plugin).process.unwrap())(plugin, &process) },
            CLAP_PROCESS_ERROR
        );
        output.into_iter().flatten().collect()
    }
    unsafe {
        for plugin in plugins {
            assert!(((*plugin).init.unwrap())(plugin));
            let configs =
                ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                    .cast::<clap_plugin_audio_ports_config>();
            assert!(((*configs).select.unwrap())(plugin, 1));
            assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
            assert!(((*plugin).start_processing.unwrap())(plugin));
        }
        assert_eq!(render(plugins[0], true), render(plugins[1], true));
        let configs = ((*plugins[0]).get_extension.unwrap())(
            plugins[0],
            CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr(),
        )
        .cast::<clap_plugin_audio_ports_config>();
        assert!(!((*configs).select.unwrap())(plugins[0], 2));
        let subject = render(plugins[0], false);
        let control = render(plugins[1], false);
        assert_eq!(subject, control);
        assert!(subject.iter().any(|value| *value != 0.0));
        for plugin in plugins {
            ((*plugin).stop_processing.unwrap())(plugin);
            ((*plugin).deactivate.unwrap())(plugin);
        }
    }
}

#[cfg(feature = "crossover")]
#[test]
fn crossover_processes_accepted_ports_after_a_restartable_parameter_edit() {
    use crate::plugin::SotfCrossover;
    use clap_sys::audio_buffer::clap_audio_buffer;
    use clap_sys::process::{CLAP_PROCESS_ERROR, clap_process};
    let host = test_host();
    let wrapper = unsafe { nih_plug::wrapper::clap::Wrapper::<SotfCrossover>::new(&*host) };
    let plugin = wrapper.clap_plugin.as_ptr();
    unsafe {
        assert!(((*plugin).init.unwrap())(plugin));
        let configs =
            ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS_CONFIG.as_ptr())
                .cast::<clap_plugin_audio_ports_config>();
        assert!(((*configs).select.unwrap())(plugin, 1));
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        crossover_set_param(plugin, "family", 1.0);
        assert!(((*plugin).start_processing.unwrap())(plugin));
        let mut input = [vec![0.25_f32; 128], vec![0.125_f32; 128]];
        let mut output = [
            vec![0.0_f32; 128],
            vec![0.0_f32; 128],
            vec![0.0_f32; 128],
            vec![0.0_f32; 128],
        ];
        let mut in_ptrs = input.each_mut().map(|x| x.as_mut_ptr());
        let mut out_ptrs = output.each_mut().map(|x| x.as_mut_ptr());
        let input_bus = clap_audio_buffer {
            data32: in_ptrs.as_mut_ptr(),
            data64: std::ptr::null_mut(),
            channel_count: 2,
            latency: 0,
            constant_mask: 0,
        };
        let mut output_bus = clap_audio_buffer {
            data32: out_ptrs.as_mut_ptr(),
            data64: std::ptr::null_mut(),
            channel_count: 4,
            latency: 0,
            constant_mask: 0,
        };
        let process = clap_process {
            steady_time: -1,
            frames_count: 128,
            transport: std::ptr::null(),
            audio_inputs: &input_bus,
            audio_outputs: &mut output_bus,
            audio_inputs_count: 1,
            audio_outputs_count: 1,
            in_events: std::ptr::null(),
            out_events: std::ptr::null(),
        };
        assert_ne!(
            ((*plugin).process.unwrap())(plugin, &process),
            CLAP_PROCESS_ERROR
        );
        assert!(output.iter().flatten().any(|sample| *sample != 0.0));
        ((*plugin).stop_processing.unwrap())(plugin);
        // While activated, the host requests three bands before restarting.
        crossover_set_param(plugin, "band_count", 1.0);
        ((*plugin).deactivate.unwrap())(plugin);

        // The host first restarts with its accepted two-band ports, then
        // explicitly accepts the requested new layout.
        output.iter_mut().for_each(|channel| channel.fill(0.0));
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        assert!(((*plugin).start_processing.unwrap())(plugin));
        assert_ne!(((*plugin).process.unwrap())(plugin, &process), CLAP_PROCESS_ERROR);
        assert!(output.iter().flatten().any(|sample| *sample != 0.0));
        ((*plugin).stop_processing.unwrap())(plugin);
        ((*plugin).deactivate.unwrap())(plugin);
        let params = ((*plugin).get_extension.unwrap())(plugin, clap_sys::ext::params::CLAP_EXT_PARAMS.as_ptr())
            .cast::<clap_sys::ext::params::clap_plugin_params>();
        let id = "band_count".bytes().fold(0_u32, |hash, byte| hash.wrapping_mul(31).wrapping_add(u32::from(byte))) & !(1 << 31);
        let mut value = -1.0;
        assert!(((*params).get_value.unwrap())(plugin, id, &mut value));
        assert_eq!(value, 1.0);
        assert!(((*configs).select.unwrap())(plugin, 2));
        assert!(((*plugin).activate.unwrap())(plugin, 48_000.0, 1, 128));
        let ports = ((*plugin).get_extension.unwrap())(plugin, CLAP_EXT_AUDIO_PORTS.as_ptr()).cast::<clap_plugin_audio_ports>();
        let mut info: clap_audio_port_info = std::mem::zeroed();
        assert!(((*ports).get.unwrap())(plugin, 0, false, &mut info));
        assert_eq!(info.channel_count, 6);
        assert!(((*params).get_value.unwrap())(plugin, id, &mut value));
        assert_eq!(value, 1.0);
        ((*plugin).deactivate.unwrap())(plugin);
    }
}
