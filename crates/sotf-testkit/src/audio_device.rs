use cpal::traits::{DeviceTrait, HostTrait};

/// Find a device for a stereo loopback fixture.
#[must_use]
pub fn find_device(
    name_part: &str,
    input: bool,
) -> Option<(cpal::Device, cpal::SupportedStreamConfig)> {
    find_device_with_min_channels(name_part, input, 2)
}

/// Prefer an exact name, or a unique partial name. Pass one channel for a mono fixture.
#[must_use]
pub fn find_device_with_min_channels(
    name_part: &str,
    input: bool,
    min_channels: u16,
) -> Option<(cpal::Device, cpal::SupportedStreamConfig)> {
    if min_channels == 0 || name_part.trim().is_empty() {
        return None;
    }
    let device = named_device(&cpal::default_host(), name_part, input)?;
    let (current, ranges) = if input {
        (
            device.default_input_config(),
            device.supported_input_configs().ok()?.collect::<Vec<_>>(),
        )
    } else {
        (
            device.default_output_config(),
            device.supported_output_configs().ok()?.collect(),
        )
    };
    let config = select_stream_config(
        ranges,
        current.ok().map(|config| config.sample_rate()),
        min_channels,
    )?;
    Some((device, config))
}

fn named_device(host: &cpal::Host, name: &str, input: bool) -> Option<cpal::Device> {
    let devices = if input {
        host.input_devices().ok()?
    } else {
        host.output_devices().ok()?
    };
    unique_named_device(
        devices.filter_map(|device| Some((device.description().ok()?.name().to_owned(), device))),
        name,
    )
}

/// A selected loopback device and its matching stream configuration.
pub type LoopbackEndpoint = (cpal::Device, cpal::SupportedStreamConfig);

/// Select float output and capture configurations on a common sample clock.
pub fn find_loopback_pair(
    name: &str,
    channels: std::ops::RangeInclusive<u16>,
    rate: Option<u32>,
) -> Option<(LoopbackEndpoint, LoopbackEndpoint)> {
    let host = cpal::default_host();
    let output = named_device(&host, name, false)?;
    let input = named_device(&host, name, true)?;
    let eligible = |config: &cpal::SupportedStreamConfigRange| {
        config.sample_format() == cpal::SampleFormat::F32 && channels.contains(&config.channels())
    };
    let outputs: Vec<_> = output
        .supported_output_configs()
        .ok()?
        .filter(eligible)
        .collect();
    let inputs: Vec<_> = input
        .supported_input_configs()
        .ok()?
        .filter(eligible)
        .collect();
    let (out_config, in_config) = common_stream_configs(&outputs, &inputs, rate)?;
    Some(((output, out_config), (input, in_config)))
}

fn common_stream_configs(
    outputs: &[cpal::SupportedStreamConfigRange],
    inputs: &[cpal::SupportedStreamConfigRange],
    rate: Option<u32>,
) -> Option<(cpal::SupportedStreamConfig, cpal::SupportedStreamConfig)> {
    let at_rate = |rate| {
        let supports_rate = |r: &&cpal::SupportedStreamConfigRange| {
            r.min_sample_rate() <= rate && rate <= r.max_sample_rate()
        };
        Some((
            outputs.iter().find(supports_rate)?.with_sample_rate(rate),
            inputs.iter().find(supports_rate)?.with_sample_rate(rate),
        ))
    };
    if let Some(rate) = rate {
        return at_rate(rate);
    }
    [48_000, 44_100, 96_000, 88_200, 176_400, 192_000]
        .into_iter()
        .find_map(at_rate)
        .or_else(|| {
            outputs.iter().find_map(|out| {
                inputs.iter().find_map(|input| {
                    let rate = out.min_sample_rate().max(input.min_sample_rate());
                    (rate <= out.max_sample_rate().min(input.max_sample_rate()))
                        .then(|| (out.with_sample_rate(rate), input.with_sample_rate(rate)))
                })
            })
        })
}

pub(crate) fn unique_named_device<N: AsRef<str>, T>(
    devices: impl Iterator<Item = (N, T)>,
    wanted: &str,
) -> Option<T> {
    let needle = wanted.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let mut matches: Vec<_> = devices
        .map(|(name, device)| (name.as_ref().to_lowercase(), device))
        .filter(|(name, _)| name.contains(&needle))
        .collect();
    if matches.iter().any(|(name, _)| name == &needle) {
        matches.retain(|(name, _)| name == &needle);
    }
    if matches.len() == 1 {
        matches.pop().map(|(_, device)| device)
    } else {
        None
    }
}

fn select_stream_config(
    configs: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
    current_rate: Option<cpal::SampleRate>,
    min_channels: u16,
) -> Option<cpal::SupportedStreamConfig> {
    let mut fallback = None;
    for config in configs {
        if config.channels() < min_channels {
            continue;
        }
        if let Some(rate) = current_rate
            && rate >= config.min_sample_rate()
            && rate <= config.max_sample_rate()
        {
            return Some(config.with_sample_rate(rate));
        }
        if fallback.is_none() {
            let rate = config.max_sample_rate();
            fallback = Some(config.with_sample_rate(rate));
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::{common_stream_configs, select_stream_config, unique_named_device};
    use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfigRange};

    fn range(channels: u16, min: u32, max: u32) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(
            channels,
            min,
            max,
            SupportedBufferSize::Unknown,
            SampleFormat::F32,
        )
    }

    #[test]
    fn loopback_requires_a_common_clock_and_honors_requested_rate() {
        let outputs = [range(2, 44_100, 768_000)];
        let inputs = [range(6, 44_100, 96_000)];
        for (requested, expected) in [(None, 48_000), (Some(96_000), 96_000)] {
            let (out, input) = common_stream_configs(&outputs, &inputs, requested).unwrap();
            assert_eq!(
                (out.sample_rate(), input.sample_rate()),
                (expected, expected)
            );
            assert_eq!((out.channels(), input.channels()), (2, 6));
        }
        assert!(common_stream_configs(&outputs, &inputs, Some(192_000)).is_none());
        assert!(
            common_stream_configs(
                &[range(2, 44_100, 48_000)],
                &[range(2, 96_000, 192_000)],
                None
            )
            .is_none()
        );
        let (out, input) = common_stream_configs(
            &[range(2, 22_050, 32_000)],
            &[range(2, 32_000, 32_000)],
            None,
        )
        .unwrap();
        assert_eq!((out.sample_rate(), input.sample_rate()), (32_000, 32_000));
    }

    #[test]
    fn overlapping_device_names_do_not_depend_on_enumeration_order() {
        let names = |entries: &[&str]| {
            entries
                .iter()
                .enumerate()
                .map(|(index, name)| (name.to_string(), index))
                .collect::<Vec<_>>()
                .into_iter()
        };
        assert_eq!(
            unique_named_device(names(&["Cable 16", "Cable"]), "cable"),
            Some(1)
        );
        assert_eq!(
            unique_named_device(names(&["Cable 16", "Cable 2"]), "Cable"),
            None
        );
        assert_eq!(
            unique_named_device(names(&["Cable", "Cable"]), "Cable"),
            None
        );
        assert_eq!(
            unique_named_device(names(&["Cable 2", "Speaker"]), "Cable"),
            Some(0)
        );
        let mono = select_stream_config([range(1, 48_000, 48_000)], Some(48_000), 1).unwrap();
        assert_eq!(mono.channels(), 1);
    }

    #[test]
    fn current_rate_in_later_discrete_range_wins_over_first_range() {
        let selected = select_stream_config(
            [range(2, 48_000, 48_000), range(2, 44_100, 44_100)],
            Some(44_100),
            2,
        )
        .unwrap();
        assert_eq!(selected.sample_rate(), 44_100);
    }

    #[test]
    fn current_rate_uses_eligible_range_and_preserves_channel_count() {
        let selected = select_stream_config(
            [range(1, 44_100, 44_100), range(4, 32_000, 96_000)],
            Some(44_100),
            2,
        )
        .unwrap();
        assert_eq!(selected.sample_rate(), 44_100);
        assert_eq!(selected.channels(), 4);
    }

    #[test]
    fn absent_or_unsupported_current_rate_keeps_first_eligible_fallback() {
        for current in [None, Some(192_000)] {
            let selected = select_stream_config(
                [
                    range(1, 48_000, 48_000),
                    range(2, 44_100, 48_000),
                    range(4, 96_000, 96_000),
                ],
                current,
                2,
            )
            .unwrap();
            assert_eq!(selected.channels(), 2);
            assert_eq!(selected.sample_rate(), 48_000);
        }
        assert!(select_stream_config([range(1, 48_000, 48_000)], Some(48_000), 2).is_none());
    }
}
