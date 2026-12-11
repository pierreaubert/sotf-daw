use std::sync::{Arc, Mutex, OnceLock};

const EQ_CURVE_POINT_COUNT: usize = 240;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EqCurveRenderData {
    pub combined_response: Vec<f64>,
    pub band_responses: Vec<Vec<f64>>,
}

#[derive(Debug)]
pub struct EqCurveRenderCache<P = u8> {
    parameters: Option<Vec<P>>,
    sample_rate: Option<f64>,
    frequencies: Vec<f64>,
    data: Arc<EqCurveRenderData>,
}

impl<P> Default for EqCurveRenderCache<P> {
    fn default() -> Self {
        Self {
            parameters: None,
            sample_rate: None,
            frequencies: Vec::new(),
            data: Arc::default(),
        }
    }
}

impl EqCurveRenderCache {
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns independently owned curve data for callers that need to edit it.
    pub fn get_or_build<F, B>(
        &mut self,
        signature: String,
        freq_points: &[f64],
        band_count: usize,
        combined_response_at: F,
        band_response_at: B,
    ) -> EqCurveRenderData
    where
        F: FnMut(f64) -> f64,
        B: FnMut(usize, f64) -> f64,
    {
        self.cached(
            signature.as_bytes(),
            None,
            freq_points,
            band_count,
            combined_response_at,
            band_response_at,
        )
        .as_ref()
        .clone()
    }
}

impl<P: PartialEq + Clone> EqCurveRenderCache<P> {
    /// Shares the response for these bands, frequencies and playback rate.
    ///
    /// Pass `None` when each band already contains its design sample rate.
    pub fn for_bands<F, B>(
        &mut self,
        bands: &[P],
        sample_rate: Option<f64>,
        frequencies: &[f64],
        combined_response_at: F,
        band_response_at: B,
    ) -> Arc<EqCurveRenderData>
    where
        F: FnMut(f64) -> f64,
        B: FnMut(usize, f64) -> f64,
    {
        self.cached(
            bands,
            sample_rate,
            frequencies,
            bands.len(),
            combined_response_at,
            band_response_at,
        )
    }

    fn cached<F, B>(
        &mut self,
        parameters: &[P],
        sample_rate: Option<f64>,
        freq_points: &[f64],
        band_count: usize,
        mut combined_response_at: F,
        mut band_response_at: B,
    ) -> Arc<EqCurveRenderData>
    where
        F: FnMut(f64) -> f64,
        B: FnMut(usize, f64) -> f64,
    {
        if self.parameters.as_deref() != Some(parameters)
            || self.sample_rate != sample_rate
            || self.frequencies != freq_points
            || self.data.band_responses.len() != band_count
        {
            self.data = Arc::new(EqCurveRenderData {
                combined_response: freq_points
                    .iter()
                    .map(|&freq| combined_response_at(freq))
                    .collect(),
                band_responses: (0..band_count)
                    .map(|band_idx| {
                        freq_points
                            .iter()
                            .map(|&freq| band_response_at(band_idx, freq))
                            .collect()
                    })
                    .collect(),
            });
            self.parameters = Some(parameters.to_vec());
            self.sample_rate = sample_rate;
            self.frequencies.clear();
            self.frequencies.extend_from_slice(freq_points);
        }

        Arc::clone(&self.data)
    }
}

pub fn eq_frequency_points() -> &'static [f64] {
    static EQ_FREQUENCY_POINTS: OnceLock<Vec<f64>> = OnceLock::new();
    EQ_FREQUENCY_POINTS
        .get_or_init(|| {
            let log_min = sotf_host::AUDIBLE_MIN_FREQ.ln();
            let log_max = sotf_host::AUDIBLE_MAX_FREQ.ln();

            (0..EQ_CURVE_POINT_COUNT)
                .map(|i| {
                    let t = i as f64 / (EQ_CURVE_POINT_COUNT - 1) as f64;
                    (log_min + t * (log_max - log_min)).exp()
                })
                .collect()
        })
        .as_slice()
}

pub fn eq_curve_cache() -> &'static Mutex<EqCurveRenderCache> {
    static EQ_CURVE_RENDER_CACHE: OnceLock<Mutex<EqCurveRenderCache>> = OnceLock::new();
    EQ_CURVE_RENDER_CACHE.get_or_init(|| Mutex::new(EqCurveRenderCache::empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn eq_frequency_points_reuses_static_grid() {
        let first = eq_frequency_points();
        let second = eq_frequency_points();

        assert_eq!(first.len(), EQ_CURVE_POINT_COUNT);
        assert_eq!(first.as_ptr(), second.as_ptr());
        assert!(first.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn cache_rebuilds_when_the_grid_or_band_count_changes_with_an_empty_signature() {
        let mut cache = EqCurveRenderCache::empty();
        let mut render =
            |grid: &[f64], bands| cache.get_or_build(String::new(), grid, bands, |f| f, |_, f| f);
        assert_eq!(render(&[100.0], 1).combined_response, [100.0]);
        assert_eq!(render(&[120.0], 1).band_responses, [[120.0]]);
        assert_eq!(render(&[120.0], 2).band_responses, [[120.0], [120.0]]);
    }

    #[test]
    fn redraw_shares_curve_samples_until_the_playback_rate_changes() {
        let mut cache = EqCurveRenderCache::default();
        let freqs = [20.0, 100.0, 1_000.0];
        let builds = Cell::new(0usize);

        let first = cache.for_bands(
            &[12, 24],
            Some(48_000.0),
            &freqs,
            |freq| {
                builds.set(builds.get() + 1);
                freq
            },
            |band, freq| freq + band as f64,
        );
        let second = cache.for_bands(
            &[12, 24],
            Some(48_000.0),
            &freqs,
            |freq| {
                builds.set(builds.get() + 1);
                freq * 2.0
            },
            |band, freq| freq * 2.0 + band as f64,
        );
        let third = cache.for_bands(
            &[12, 24],
            Some(96_000.0),
            &freqs,
            |freq| {
                builds.set(builds.get() + 1);
                freq * 3.0
            },
            |band, freq| freq * 3.0 + band as f64,
        );

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.combined_response, freqs);
        assert_eq!(third.combined_response, [60.0, 300.0, 3000.0]);
        assert_eq!(builds.get(), freqs.len() * 2);
    }
}
