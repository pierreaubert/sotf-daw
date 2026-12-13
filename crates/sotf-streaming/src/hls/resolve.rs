use super::consts::MAX_PLAYLIST_BYTES;
use super::fetch::fetch_text;
use super::hls_byte_range::HlsByteRange;
use super::parse::parse_master_playlist;
use super::parse::parse_media_playlist;
use super::types::PendingByteRange;
use super::types::ResolvedPlaylist;
use reqwest::blocking::Client;
use std::io::{self};
use url::Url;

pub(super) fn resolve_playlist(
    client: &Client,
    playlist_url: &Url,
    playlist_text: &str,
) -> io::Result<ResolvedPlaylist> {
    if let Some(variant) = parse_master_playlist(playlist_url, playlist_text)? {
        let variant_text = fetch_text(client, &variant, MAX_PLAYLIST_BYTES)?;
        parse_media_playlist(&variant, &variant_text)
    } else {
        parse_media_playlist(playlist_url, playlist_text)
    }
}

pub(super) fn resolve_byte_range(
    pending: PendingByteRange,
    url: &Url,
    previous: &mut Option<(Url, u64)>,
) -> io::Result<HlsByteRange> {
    let offset = match pending.offset {
        Some(offset) => offset,
        None => previous
            .as_ref()
            .filter(|(previous_url, _)| previous_url == url)
            .map(|(_, end)| *end)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "implicit HLS byte range requires a preceding range on the same resource",
                )
            })?,
    };
    let range = HlsByteRange {
        offset,
        length: pending.length,
    };
    *previous = Some((url.clone(), range.end_exclusive()?));
    Ok(range)
}

/// Resolve a `#EXT-X-MAP` `BYTERANGE` attribute (RFC 8216 §4.3.2.5).
///
/// Unlike `#EXT-X-BYTERANGE`, an omitted offset on `#EXT-X-MAP` always starts
/// at byte offset `0` of the map resource rather than continuing from a
/// preceding byte range.
pub(super) fn resolve_map_byte_range(pending: PendingByteRange) -> io::Result<HlsByteRange> {
    let range = HlsByteRange {
        offset: pending.offset.unwrap_or(0),
        length: pending.length,
    };
    range.end_exclusive()?;
    Ok(range)
}
