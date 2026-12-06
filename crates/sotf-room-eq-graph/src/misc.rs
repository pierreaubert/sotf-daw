use roomeq_model::DspChainOutput;

fn canonical_speaker_rank(name: &str) -> (usize, &str) {
    let rank = match name.to_ascii_uppercase().as_str() {
        "L" | "FL" | "LEFT" => 0,
        "R" | "FR" | "RIGHT" => 1,
        "C" | "FC" | "CENTER" | "CENTRE" => 2,
        "LFE" | "SUB" | "SW" | "SUBWOOFER" => 3,
        "SL" | "LS" | "LSS" | "SURROUND_LEFT" => 4,
        "SR" | "RS" | "RSS" | "SURROUND_RIGHT" => 5,
        "BL" | "LB" | "RL" | "LRS" | "BACK_LEFT" | "REAR_LEFT" => 6,
        "BR" | "RB" | "RR" | "RRS" | "BACK_RIGHT" | "REAR_RIGHT" => 7,
        "TFL" | "FHL" | "HFL" | "HL" | "TOP_FRONT_LEFT" => 8,
        "TFR" | "FHR" | "HFR" | "HR" | "TOP_FRONT_RIGHT" => 9,
        "TML" | "TOP_MIDDLE_LEFT" => 10,
        "TMR" | "TOP_MIDDLE_RIGHT" => 11,
        "TBL" | "TRL" | "RHL" | "HBL" | "TOP_BACK_LEFT" | "TOP_REAR_LEFT" => 12,
        "TBR" | "TRR" | "RHR" | "HBR" | "TOP_BACK_RIGHT" | "TOP_REAR_RIGHT" => 13,
        _ => 100,
    };
    (rank, name)
}

pub(super) fn sorted_channel_names(output: &DspChainOutput) -> Vec<String> {
    let mut names: Vec<_> = output.channels.keys().cloned().collect();
    names.sort_by(|a, b| canonical_speaker_rank(a).cmp(&canonical_speaker_rank(b)));
    names
}

pub(super) fn single_channel_matrix_parameters(
    channel_count: usize,
    source_index: usize,
    destination_index: usize,
    gain: f64,
    label: String,
    metadata: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut matrix = vec![0.0_f32; channel_count * channel_count];
    if source_index < channel_count && destination_index < channel_count {
        matrix[destination_index * channel_count + source_index] = gain as f32;
    }
    let mut parameters = serde_json::json!({
        "label": label,
        "input_channels": channel_count,
        "output_channels": channel_count,
        "matrix": matrix,
    });
    if let Some(metadata) = metadata {
        parameters["metadata"] = metadata;
    }
    parameters
}
