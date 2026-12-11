use super::misc::ensure_available;

pub(super) fn read_channel_data<'a>(
    data: &'a [u8],
    start: usize,
    track_end: usize,
    len: usize,
    message_name: &str,
) -> Result<&'a [u8], String> {
    ensure_available(start, len, track_end, message_name)?;
    let bytes = &data[start..start + len];
    if let Some((index, byte)) = bytes
        .iter()
        .copied()
        .enumerate()
        .find(|(_, b)| b & 0x80 != 0)
    {
        return Err(format!(
            "{message_name} data byte {} has high bit set: 0x{:02X}",
            index + 1,
            byte
        ));
    }
    Ok(bytes)
}

pub(super) fn read_tempo_us_per_beat(data: &[u8], pos: usize) -> Result<u32, String> {
    let bytes = data
        .get(pos..pos + 3)
        .ok_or_else(|| "Truncated Set Tempo meta event".to_string())?;
    let tempo = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
    if tempo == 0 {
        return Err("Set Tempo meta event has zero microseconds per beat".to_string());
    }
    Ok(tempo)
}

pub(super) fn read_vlq_in_track(
    data: &[u8],
    pos: &mut usize,
    track_end: usize,
    context: &str,
) -> Result<u64, String> {
    let mut value: u64 = 0;
    for _ in 0..4 {
        if *pos >= track_end {
            return Err(format!("Truncated {context} VLQ at track boundary"));
        }
        let byte = data[*pos];
        *pos += 1;
        value = (value << 7) | u64::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(format!("{context} VLQ too long"))
}

pub(super) fn read_u16_be(data: &[u8], pos: &mut usize) -> u16 {
    let val = (u16::from(data[*pos]) << 8) | u16::from(data[*pos + 1]);
    *pos += 2;
    val
}

pub(super) fn read_u32_be(data: &[u8], pos: &mut usize) -> u32 {
    let val = (u32::from(data[*pos]) << 24)
        | (u32::from(data[*pos + 1]) << 16)
        | (u32::from(data[*pos + 2]) << 8)
        | u32::from(data[*pos + 3]);
    *pos += 4;
    val
}
