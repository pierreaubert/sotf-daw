use super::types::NodeId;

#[derive(Clone)]
pub struct GraphNode {
    pub id: NodeId,
    pub name: String,
    pub(super) input_channels: usize,
    pub(super) output_channels: usize,
    pub(super) bypassed: bool,
}

impl GraphNode {
    #[must_use]
    pub fn new(id: NodeId, name: String, input_channels: usize, output_channels: usize) -> Self {
        Self {
            id,
            name,
            input_channels,
            output_channels,
            bypassed: false,
        }
    }
    #[must_use]
    pub fn input_channels(&self) -> usize {
        self.input_channels
    }
    #[must_use]
    pub fn output_channels(&self) -> usize {
        self.output_channels
    }
}
