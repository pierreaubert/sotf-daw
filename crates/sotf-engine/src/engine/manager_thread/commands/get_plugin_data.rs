use super::{ManagerCommandHandler, ManagerContext, ManagerResponse};
use crate::engine::ProcessingCommand;

/// Request data from a plugin in the processing chain.
pub struct GetPluginDataCommand(pub usize);

impl ManagerCommandHandler for GetPluginDataCommand {
    fn execute(&self, ctx: &mut ManagerContext) -> ManagerResponse {
        let index = self.0;
        let request_id = match ctx
            .processing
            .send_command(ProcessingCommand::GetPluginData(index))
        {
            Ok(request_id) => request_id,
            Err(e) => return ManagerResponse::Error(e),
        };

        // Wait for response from processing thread with timeout (blocking, no polling).
        // GetPluginData is time-sensitive for UI, so we wait briefly.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);

        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match ctx.processing.recv_response_for(request_id, remaining) {
                Ok(super::super::super::ProcessingResponse::PluginData(data)) => {
                    return ManagerResponse::PluginData(data);
                }
                Ok(super::super::super::ProcessingResponse::Error(e)) => {
                    return ManagerResponse::Error(e);
                }
                Ok(_) => {
                    // Ignore unexpected responses (e.g. from previous timed out requests)
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    ctx.processing.cancel_request(request_id);
                    ctx.processing.abandon_request(request_id);
                    return ManagerResponse::Error("Timeout waiting for plugin data".to_string());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    ctx.processing.abandon_request(request_id);
                    return ManagerResponse::Error(
                        "Processing thread exited while waiting for plugin data".to_string(),
                    );
                }
            }
        }
    }
}
