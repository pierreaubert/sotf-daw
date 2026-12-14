mod http_range;
mod http_source;
mod icy;
pub mod mpd_source;
mod server;

#[cfg(feature = "hls")]
mod hls;

pub use http_source::{HttpMediaSource, StreamMetadata};
pub use icy::IcyMetadata;
pub use mpd_source::MpdStreamSource;
pub use server::{
    PcmStreamChunk, PcmStreamFormat, PcmStreamHandle, PcmStreamServer, PcmStreamServerConfig,
    PcmStreamStats,
};

#[cfg(feature = "hls")]
pub use hls::HlsSource;

/// Internal parser wrappers exposed for property tests and `streaming-fuzzer`.
#[doc(hidden)]
pub mod fuzz_support {
    use reqwest::header::{CONTENT_RANGE, HeaderMap, HeaderValue};
    use std::io;

    pub fn parse_content_range_str(value: &str) -> io::Result<(u64, u64, Option<u64>)> {
        let mut headers = HeaderMap::new();
        let hv = HeaderValue::from_str(value)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid header value"))?;
        headers.insert(CONTENT_RANGE, hv);
        let range = crate::http_range::parse_content_range(&headers)?;
        Ok((range.start, range.end, range.total))
    }

    #[cfg(feature = "hls")]
    pub fn parse_hls_playlist_str(base_url: &str, playlist: &str) -> io::Result<usize> {
        let url = url::Url::parse(base_url)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        crate::hls::parse_media_playlist_segment_count(&url, playlist)
    }
}
