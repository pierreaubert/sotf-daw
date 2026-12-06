use super::audio_sample::AudioSample;

pub(super) struct DelayBuffer<T: AudioSample> {
    pub(super) buffer: Vec<T>,
    pub(super) pos: usize,
    pub(super) delay: usize,
    pub(super) channels: usize,
}

impl<T: AudioSample> DelayBuffer<T> {
    pub(super) fn new(max_delay_samples: usize, channels: usize) -> Self {
        let max_delay = max_delay_samples.max(1);
        Self {
            buffer: vec![T::default(); max_delay * channels],
            pos: 0,
            delay: max_delay,
            channels,
        }
    }

    #[inline]
    pub(super) fn process_frame(&mut self, input: &[T], output: &mut [T]) {
        debug_assert_eq!(input.len(), self.channels);
        debug_assert_eq!(output.len(), self.channels);

        let base = self.pos * self.channels;
        let buf_slice = &mut self.buffer[base..base + self.channels];
        output[..self.channels].copy_from_slice(buf_slice);
        buf_slice.copy_from_slice(&input[..self.channels]);
        self.pos = (self.pos + 1) % self.delay;
    }

    #[cfg(test)]
    pub(super) fn delay(&self) -> usize {
        self.delay
    }

    #[allow(dead_code)]
    pub(super) fn process_frame_in_place(&mut self, frame: &mut [T]) {
        debug_assert_eq!(frame.len(), self.channels);
        let base = self.pos * self.channels;
        frame.swap_with_slice(&mut self.buffer[base..base + self.channels]);
        self.pos = (self.pos + 1) % self.delay;
    }

    /// Block-oriented delay transfer using contiguous slice copies across ring wraparound.
    #[allow(dead_code)]
    pub(super) fn process_block(&mut self, input: &[T], output: &mut [T], num_frames: usize) {
        let ch = self.channels;
        debug_assert_eq!(input.len(), num_frames * ch);
        debug_assert_eq!(output.len(), num_frames * ch);
        let mut done = 0usize;
        while done < num_frames {
            let chunk = (num_frames - done).min(self.delay - self.pos);
            let samples = chunk * ch;
            let buf_start = self.pos * ch;
            let io_start = done * ch;
            let buf_slice = &mut self.buffer[buf_start..buf_start + samples];
            output[io_start..io_start + samples].copy_from_slice(buf_slice);
            buf_slice.copy_from_slice(&input[io_start..io_start + samples]);
            self.pos += chunk;
            if self.pos == self.delay {
                self.pos = 0;
            }
            done += chunk;
        }
    }

    /// Block-oriented in-place delay swap using contiguous slice swaps across ring wraparound.
    #[allow(dead_code)]
    pub(super) fn process_block_in_place(&mut self, buffer: &mut [T], num_frames: usize) {
        let ch = self.channels;
        debug_assert_eq!(buffer.len(), num_frames * ch);
        let mut done = 0usize;
        while done < num_frames {
            let chunk = (num_frames - done).min(self.delay - self.pos);
            let samples = chunk * ch;
            let buf_start = self.pos * ch;
            let io_start = done * ch;
            buffer[io_start..io_start + samples]
                .swap_with_slice(&mut self.buffer[buf_start..buf_start + samples]);
            self.pos += chunk;
            if self.pos == self.delay {
                self.pos = 0;
            }
            done += chunk;
        }
    }

    pub(super) fn reset(&mut self) {
        self.buffer.fill(T::default());
        self.pos = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_delay_matches_frame_by_frame_across_wraparounds() {
        for delay in [1usize, 3, 7, 16] {
            for channels in [1usize, 2, 6] {
                let mut ref_buf = DelayBuffer::<f32>::new(delay, channels);
                let mut blk_buf = DelayBuffer::<f32>::new(delay, channels);
                let mut ip_buf = DelayBuffer::<f32>::new(delay, channels);

                for block_frames in [0usize, 1, 5, 19, 32] {
                    let input: Vec<f32> = (0..block_frames * channels)
                        .map(|i| (i as f32 + 1.0) * 0.125)
                        .collect();
                    let mut ref_out = vec![0.0_f32; input.len()];
                    for f in 0..block_frames {
                        let s = f * channels;
                        ref_buf.process_frame(&input[s..s + channels], &mut ref_out[s..s + channels]);
                    }
                    let mut blk_out = vec![0.0_f32; input.len()];
                    blk_buf.process_block(&input, &mut blk_out, block_frames);
                    let mut ip_out = input.clone();
                    ip_buf.process_block_in_place(&mut ip_out, block_frames);

                    assert_eq!(blk_out, ref_out);
                    assert_eq!(ip_out, ref_out);
                }
            }
        }
    }
}
