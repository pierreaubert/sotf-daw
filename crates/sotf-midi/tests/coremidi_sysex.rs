#![cfg(target_os = "macos")]

use midir::MidiOutput;
use midir::os::unix::VirtualOutput;
use sotf_audio_player_midi::{MidiManager, TimedMidiMessage};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

fn connect(manager: &mut MidiManager, port: &str) -> Receiver<TimedMidiMessage> {
    let devices = manager.list_input_devices().unwrap();
    let matches: Vec<_> = devices.iter().filter(|d| d.name.contains(port)).collect();
    assert_eq!(matches.len(), 1, "expected our private virtual source");
    let (tx, rx) = mpsc::channel();
    manager
        .connect_input_by_name_timed(&matches[0].name, move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
    rx
}

#[test]
#[ignore = "requires the macOS MIDI service"]
fn clock_inside_sysex_survives_native_packetization_and_reconnect() {
    let name = format!("SOTF SysEx QA {}", std::process::id());
    let create_source = || {
        MidiOutput::new(&name)
            .unwrap()
            .create_virtual(&name)
            .unwrap()
    };
    let mut source = create_source();
    let mut manager = MidiManager::new().unwrap();
    let events = connect(&mut manager, &name);
    let timeout = Duration::from_secs(2);
    source.send(&[0xF0, 0x7D, 0x11]).unwrap();
    source.send(&[0xF8]).unwrap();
    source.send(&[0x22, 0xF7]).unwrap();
    let clock = events.recv_timeout(timeout).unwrap();
    assert_eq!(clock.message.to_bytes(), [0xF8]);
    let complete = events.recv_timeout(timeout).unwrap();
    assert_eq!(complete.message.to_bytes(), [0xF0, 0x7D, 0x11, 0x22, 0xF7]);
    assert_eq!(clock.connection_id, complete.connection_id);
    assert!(clock.sequence <= complete.sequence);

    source.send(&[0xF0, 0x7D, 0x33]).unwrap();
    manager.disconnect_input();
    drop(source);
    let mut source = create_source();
    let events = connect(&mut manager, &name);
    source.send(&[0xF0, 0x7D, 0x44, 0xF7]).unwrap();
    let reconnected = events.recv_timeout(timeout).unwrap();
    assert_ne!(complete.connection_id, reconnected.connection_id);
    assert_eq!(reconnected.message.to_bytes(), [0xF0, 0x7D, 0x44, 0xF7]);
}
