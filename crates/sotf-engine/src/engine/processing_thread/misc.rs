use super::ProcessingRequest;
use crate::EngineOversamplingPolicy;
use sotf_plugins::{Plugin, PluginHost};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Duration;

/// Helper to send a message with backpressure handling and interruption support.
/// Uses `crossbeam::channel::Select` to wake immediately on queue space or an
/// arriving command without polling sleeps.
pub(super) fn send_or_interrupt<T>(
    tx: &crossbeam::channel::Sender<T>,
    rx: &crossbeam::channel::Receiver<ProcessingRequest>,
    msg: T,
) -> Result<Option<(ProcessingRequest, Option<T>)>, String> {
    let msg = match tx.try_send(msg) {
        Ok(()) => return Ok(None),
        Err(crossbeam::channel::TrySendError::Full(returned_msg)) => returned_msg,
        Err(crossbeam::channel::TrySendError::Disconnected(_)) => {
            return Err("Channel disconnected".to_string());
        }
    };
    if let Ok(cmd) = rx.try_recv() {
        return Ok(Some((cmd, Some(msg))));
    }

    let mut msg = Some(msg);
    let mut sel = crossbeam::channel::Select::new();
    let send_idx = sel.send(tx);
    let recv_idx = sel.recv(rx);
    match sel.select_timeout(Duration::from_millis(200)) {
        Ok(oper) => match oper.index() {
            i if i == send_idx => {
                oper.send(tx, msg.take().unwrap())
                    .map_err(|_| "Channel disconnected".to_string())?;
                Ok(None)
            }
            i if i == recv_idx => match oper.recv(rx) {
                Ok(cmd) => Ok(Some((cmd, msg.take()))),
                Err(_) => Err("Command channel disconnected".to_string()),
            },
            _ => unreachable!(),
        },
        Err(_) => Err("Processing queue stuck for >200ms".to_string()),
    }
}

pub(super) fn configure_host_oversampling(
    host: &mut PluginHost,
    policy: EngineOversamplingPolicy,
) -> Result<(), String> {
    host.set_plugin_preferred_oversampling_enabled(policy.plugin_preferred_enabled())?;
    host.set_forced_oversampling_factor(policy.forced_factor())
}

/// Create a plugin from configuration
pub(super) fn create_plugin(
    plugin_type: &str,
    parameters: &serde_json::Value,
    channels: usize,
    sample_rate: u32,
) -> Result<Box<dyn Plugin>, String> {
    sotf_plugins::create_plugin(plugin_type, parameters, channels, sample_rate)
}
