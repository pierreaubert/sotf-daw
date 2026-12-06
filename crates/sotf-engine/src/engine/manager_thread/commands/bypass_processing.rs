use super::{ManagerCommandHandler, ManagerContext, ManagerResponse};
use crate::engine::ProcessingCommand;
use std::sync::Arc;

/// Bypass or re-enable the processing chain.
pub struct BypassProcessingCommand(pub bool);

impl ManagerCommandHandler for BypassProcessingCommand {
    fn execute(&self, ctx: &mut ManagerContext) -> ManagerResponse {
        let bypass = self.0;
        log::debug!("[Manager Thread] Bypass processing: {}", bypass);

        let request_id = match ctx
            .processing
            .send_command(ProcessingCommand::Bypass(bypass))
        {
            Ok(request_id) => request_id,
            Err(e) => return ManagerResponse::Error(e),
        };

        match super::super::wait::wait_for_processing_ack(
            ctx.processing,
            request_id,
            std::time::Duration::from_millis(super::super::consts::PROCESSING_COMMAND_TIMEOUT_MS),
        ) {
            Ok(()) => {
                let mut new_state = (**ctx.state.load()).clone();
                let host_channels = new_state.num_channels;
                let host_rate = new_state.sample_rate;
                if let Err(e) = super::super::state_helpers::sync_playback_output(
                    ctx.playback,
                    &mut new_state,
                    ctx.config.output_sample_rate,
                    ctx.config.output_channels,
                    host_channels,
                    host_rate,
                    bypass,
                ) {
                    log::warn!(
                        "[Manager Thread] Playback reconfigure after bypass toggle failed: {}",
                        e
                    );
                }
                ctx.state.store(Arc::new(new_state));
                ManagerResponse::Ok
            }
            Err(e) => ManagerResponse::Error(e),
        }
    }
}
