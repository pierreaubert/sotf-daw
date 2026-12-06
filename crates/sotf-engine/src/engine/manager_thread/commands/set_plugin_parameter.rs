use super::{ManagerCommandHandler, ManagerContext, ManagerResponse};
use crate::engine::ProcessingCommand;

/// Set a parameter on a plugin in the processing chain.
pub struct SetPluginParameterCommand {
    pub plugin_index: usize,
    pub param_id: String,
    pub value: String,
}

impl ManagerCommandHandler for SetPluginParameterCommand {
    fn execute(&self, ctx: &mut ManagerContext) -> ManagerResponse {
        log::trace!(
            "[Manager Thread] Set plugin {} parameter {} = {}",
            self.plugin_index,
            self.param_id,
            self.value
        );

        let request_id = match ctx
            .processing
            .send_command(ProcessingCommand::SetParameter {
                plugin_index: self.plugin_index,
                param_id: self.param_id.clone(),
                value: self.value.clone(),
            }) {
            Ok(request_id) => request_id,
            Err(e) => return ManagerResponse::Error(e),
        };

        match super::super::wait::wait_for_parameter_update(
            ctx.processing,
            request_id,
            std::time::Duration::from_millis(super::super::consts::PROCESSING_COMMAND_TIMEOUT_MS),
        ) {
            Ok((output_channels, output_sample_rate, latency_samples)) => {
                let mut new_state = (**ctx.state.load()).clone();
                let bypassed = new_state.processing_bypassed;
                new_state.plugin_latency_samples = latency_samples;
                if let Err(error) = super::super::state_helpers::sync_playback_output(
                    ctx.playback,
                    &mut new_state,
                    ctx.config.output_sample_rate,
                    ctx.config.output_channels,
                    output_channels,
                    output_sample_rate,
                    bypassed,
                ) {
                    let reason = format!(
                        "Parameter update committed, but playback output reconfiguration failed: {error}"
                    );
                    new_state.last_error = Some(reason.clone());
                    ctx.state.store(std::sync::Arc::new(new_state));
                    return ManagerResponse::Error(reason);
                }
                ctx.state.store(std::sync::Arc::new(new_state));
                ManagerResponse::Ok
            }
            Err(e) => ManagerResponse::Error(e),
        }
    }
}
