// Rust guideline compliant 2026-02-21
use crate::message::MidiMessage;

/// A MIDI input message with timing and connection provenance.
///
/// Timestamps are microseconds from the MIDI backend's clock for this
/// connection. They are not audio-frame or wall-clock timestamps.
#[derive(Debug, Clone, PartialEq)]
pub struct TimedMidiMessage {
    /// Time of the first packet for `SysEx`, or the callback time otherwise.
    pub timestamp_micros: u64,
    /// Timestamp supplied by the backend for the callback that completed this
    /// message. A backend that assembles `SysEx` may supply only its start time.
    pub received_at_micros: u64,
    /// Input port index used when the connection was opened.
    pub port_index: usize,
    /// Monotonic identity assigned to each input connection from a manager.
    pub connection_id: u64,
    /// Index of the callback that completed this event. Fragments consume
    /// indices even when no event is emitted. Order by this field for delivery
    /// order, retaining emission order for events from the same callback.
    pub sequence: u64,
    /// Parsed MIDI payload.
    pub message: MidiMessage,
}
