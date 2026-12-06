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
                let prev_rate = if new_state.processing_bypassed {
                    ctx.config.output_sample_rate
                } else {
                    new_state.sample_rate
                };
                let target_rate = if bypass {
                    ctx.config.output_sample_rate
                } else {
                    new_state.sample_rate
                };
                new_state.processing_bypassed = bypass;
                if target_rate > 0 && target_rate != prev_rate && new_state.playback_channels > 0 {
                    match ctx
                        .playback
                        .reconfigure(target_rate, new_state.playback_channels)
                    {
                        Ok(actual) => {
                            super::super::thread_event_visitor::adopt_output_generation(
                                &mut new_state,
                                actual.output_generation,
                            );
                            new_state.playback_channels = actual.channels;
                        }
                        Err(e) => {
                            log::warn!(
                                "[Manager Thread] Playback reconfigure after bypass toggle failed: {}",
                                e
                            );
                        }
                    }
                }
                ctx.state.store(Arc::new(new_state));
                ManagerResponse::Ok
            }
            Err(e) => ManagerResponse::Error(e),
        }
    }
}
