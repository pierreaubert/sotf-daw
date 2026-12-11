use super::misc::is_realtime_status;
use crate::error::{MidiError, Result};
use crate::input_event::TimedMidiMessage;
use crate::message::MidiMessage;

pub(super) const MAX_SYSEX_BYTES: usize = 1024 * 1024;

/// Tracks callbacks and assembles fragmented `SysEx` messages for one input connection.
pub(super) struct InputBuffer {
    /// In-progress multi-packet `SysEx` payload.
    pub(super) sysex: Vec<u8>,
    /// Ignore the remainder of a rejected `SysEx` without retaining it.
    discarding_sysex: bool,
    discarded_sysex_count: u64,
    sysex_started_at_micros: Option<u64>,
    next_sequence: u64,
}

impl InputBuffer {
    pub(super) fn new() -> Self {
        Self {
            sysex: Vec::with_capacity(256),
            discarding_sysex: false,
            discarded_sysex_count: 0,
            sysex_started_at_micros: None,
            next_sequence: 0,
        }
    }

    pub(super) fn discarded_sysex_count(&self) -> u64 {
        self.discarded_sysex_count
    }

    pub(super) fn dispatch_timed_messages(
        &mut self,
        timestamp_micros: u64,
        port_index: usize,
        connection_id: u64,
        bytes: &[u8],
        mut emit: impl FnMut(TimedMidiMessage),
    ) {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        let sysex_packet =
            bytes.first() == Some(&0xF0) || !self.sysex.is_empty() || self.discarding_sysex;
        let mut parse = |part: &[u8]| {
            if part.is_empty() {
                return;
            }
            if part[0] == 0xF0 {
                self.sysex_started_at_micros = Some(timestamp_micros);
            }
            let completes_sysex =
                (part[0] == 0xF0 || !self.sysex.is_empty()) && part.last() == Some(&0xF7);
            let Some(Ok(message)) = self.parse_message(part) else {
                return;
            };
            let started_at = if completes_sysex {
                self.sysex_started_at_micros
                    .take()
                    .unwrap_or(timestamp_micros)
            } else {
                timestamp_micros
            };
            emit(TimedMidiMessage {
                timestamp_micros: started_at,
                received_at_micros: timestamp_micros,
                port_index,
                connection_id,
                sequence,
                message,
            });
        };

        // CoreMIDI may deliver an assembled SysEx with clock or transport bytes
        // embedded. Those are independent messages even inside a SysEx transfer.
        let mut remaining = bytes;
        if sysex_packet {
            while let Some(index) = remaining.iter().position(|&byte| is_realtime_status(byte)) {
                parse(&remaining[..index]);
                parse(&remaining[index..=index]);
                remaining = &remaining[index + 1..];
            }
        }
        parse(remaining);
    }

    pub(super) fn parse_message(&mut self, message: &[u8]) -> Option<Result<MidiMessage>> {
        if message.is_empty() {
            return Some(MidiMessage::from_bytes(message));
        }

        if self.discarding_sysex {
            if message.len() == 1 && is_realtime_status(message[0]) {
                return Some(MidiMessage::from_bytes(message));
            }
            if message[0] < 0x80 {
                if message.last() == Some(&0xF7) {
                    self.discarding_sysex = false;
                }
                return None;
            }
            self.discarding_sysex = false;
            if message[0] == 0xF7 {
                return None;
            }
        }

        if !self.sysex.is_empty() {
            if message.len() == 1 && is_realtime_status(message[0]) {
                return Some(MidiMessage::from_bytes(message));
            }
            if message[0] == 0xF0 {
                self.sysex.clear();
                self.discarded_sysex_count = self.discarded_sysex_count.saturating_add(1);
            } else if message[0] >= 0x80 && message[0] != 0xF7 {
                self.sysex.clear();
                self.discarded_sysex_count = self.discarded_sysex_count.saturating_add(1);
                return self.parse_message(message);
            }
            if message.len() > MAX_SYSEX_BYTES - self.sysex.len() {
                self.sysex.clear();
                self.discarding_sysex = message.last() != Some(&0xF7);
                self.discarded_sysex_count = self.discarded_sysex_count.saturating_add(1);
                return Some(Err(MidiError::InvalidMessage(
                    "SysEx exceeds the input size limit".into(),
                )));
            }
            self.sysex.extend_from_slice(message);
            if message.last() == Some(&0xF7) {
                let data = self.sysex.clone();
                self.sysex.clear();
                self.sysex.shrink_to(256);
                return Some(Ok(MidiMessage::from_sysex_buffer(data)));
            }
            return None;
        }

        if message[0] == 0xF0 && message.len() > MAX_SYSEX_BYTES {
            self.discarding_sysex = message.last() != Some(&0xF7);
            self.discarded_sysex_count = self.discarded_sysex_count.saturating_add(1);
            return Some(Err(MidiError::InvalidMessage(
                "SysEx exceeds the input size limit".into(),
            )));
        }

        if message[0] == 0xF0 && message.last() != Some(&0xF7) {
            self.sysex.extend_from_slice(message);
            return None;
        }

        Some(MidiMessage::from_bytes(message))
    }
}
