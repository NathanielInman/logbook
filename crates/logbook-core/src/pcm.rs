//! Turns what a sound card hands over (any rate, any channel count, floats)
//! into what every meeting chunk holds: 16 kHz mono 16-bit, the format
//! `pw-record` writes on Linux. The Windows and macOS recorders run their
//! samples through this.

/// The rate every chunk is written at.
pub const RATE: u32 = 16_000;

/// A streaming downmix and resample to [`RATE`] mono.
///
/// Each output sample averages the input samples that fall in its 1/16000 s
/// slot, which also keeps most of what lies above 8 kHz out of the result.
/// Below 16 kHz (a Bluetooth headset at 8 kHz) it interpolates instead.
#[derive(Debug, Clone)]
pub struct Mono16k {
    channels: usize,
    /// Output samples per input frame.
    step: f64,
    /// Up: where the next output falls between `prev` and the next frame.
    /// Down: how much of the current output slot is filled.
    pos: f64,
    acc: f64,
    prev: f64,
}

impl Mono16k {
    pub fn new(rate: u32, channels: u16) -> Mono16k {
        Mono16k {
            channels: channels.max(1) as usize,
            step: RATE as f64 / rate.max(1) as f64,
            pos: 0.0,
            acc: 0.0,
            prev: 0.0,
        }
    }

    /// Takes interleaved frames and appends the samples they complete.
    pub fn push(&mut self, interleaved: &[f32], out: &mut Vec<i16>) {
        for frame in interleaved.chunks_exact(self.channels) {
            let x = frame.iter().map(|s| *s as f64).sum::<f64>() / self.channels as f64;
            if self.step <= 1.0 {
                self.down(x, out);
            } else {
                self.up(x, out);
            }
        }
    }

    fn down(&mut self, x: f64, out: &mut Vec<i16>) {
        let mut weight = self.step;
        // A hair of slack, so three thirds of a slot close it.
        if self.pos + weight >= 1.0 - 1e-9 {
            // This frame closes the slot; what is left starts the next one.
            let fill = 1.0 - self.pos;
            self.acc += x * fill;
            out.push(to_i16(self.acc));
            weight = (weight - fill).max(0.0);
            self.acc = 0.0;
            self.pos = 0.0;
        }
        self.acc += x * weight;
        self.pos += weight;
    }

    fn up(&mut self, x: f64, out: &mut Vec<i16>) {
        // Outputs between the previous frame and this one, at fractions
        // pos, pos + 1/step, ... of the way.
        while self.pos < 1.0 {
            out.push(to_i16(self.prev + (x - self.prev) * self.pos));
            self.pos += 1.0 / self.step;
        }
        self.pos -= 1.0;
        self.prev = x;
    }
}

fn to_i16(x: f64) -> i16 {
    (x.clamp(-1.0, 1.0) * i16::MAX as f64).round() as i16
}

/// Little-endian bytes for a WAV file's data.
pub fn le_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(rate: u32, channels: u16, frames: &[f32], chunk: usize) -> Vec<i16> {
        let mut m = Mono16k::new(rate, channels);
        let mut out = vec![];
        for c in frames.chunks(chunk * channels as usize) {
            m.push(c, &mut out);
        }
        out
    }

    #[test]
    fn a_second_is_a_second_at_any_rate() {
        for (rate, ch) in [
            (48_000, 2),
            (44_100, 1),
            (16_000, 1),
            (8_000, 1),
            (96_000, 6),
        ] {
            let frames = vec![0.25f32; rate as usize * ch as usize];
            for chunk in [1, 441, 480, 1024] {
                let out = run(rate, ch, &frames, chunk);
                assert!(
                    (out.len() as i64 - RATE as i64).abs() <= 1,
                    "{rate} Hz x{ch} in chunks of {chunk}: {} samples",
                    out.len()
                );
                let mid = out[out.len() / 2];
                assert!((mid - 8192).abs() <= 1, "{rate}: {mid}");
            }
        }
    }

    #[test]
    fn channels_are_averaged_and_clipped() {
        // Left loud, right silent: half.
        let out = run(16_000, 2, &[1.0, 0.0, 1.0, 0.0], 2);
        assert_eq!(out, vec![16384, 16384]);
        let out = run(16_000, 1, &[2.0, -2.0], 2);
        assert_eq!(out, vec![i16::MAX, -i16::MAX]);
    }

    #[test]
    fn three_to_one_averages_each_slot() {
        let out = run(48_000, 1, &[0.0, 0.3, 0.6, 0.3, 0.3, 0.3], 6);
        assert_eq!(out, vec![to_i16(0.3), to_i16(0.3)]);
    }

    #[test]
    fn up_interpolates() {
        // 8 kHz ramp: every other output sits halfway, a frame behind.
        let out = run(8_000, 1, &[0.0, 0.5, 1.0], 3);
        assert_eq!(out, vec![0, 0, 0, to_i16(0.25), to_i16(0.5), to_i16(0.75)]);
    }

    #[test]
    fn bytes_are_little_endian() {
        assert_eq!(le_bytes(&[1, -2]), vec![1, 0, 0xfe, 0xff]);
    }
}
