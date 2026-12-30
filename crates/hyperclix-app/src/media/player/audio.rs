//! FFmpeg audio decoding, 48 kHz stereo resampling, gain ramping, and OS audio playback push.
use super::{PlayerControl, decode::send_decoder_packet};
use crate::{media::MEDIA_AUDIO_RATE, sys::audio::MediaAudioOut};
use anyhow::{Result, ensure};
use ffmpeg_next as av;
use std::sync::{Arc, atomic::Ordering};

const GAIN_RAMP_FRAMES: usize = 64;

pub(super) struct AudioTrack {
    decoder: av::codec::decoder::Audio,
    frame: av::frame::Audio,
    resampler: Option<(
        (av::format::Sample, av::ChannelLayout, u32),
        av::software::resampling::Context,
    )>,
    output: MediaAudioOut,
    control: Arc<PlayerControl>,
    current_scale: f64,
    base: f64,
    last_packet_pts: Option<f64>,
    first_frame_logged: bool,
    dropped_logged: bool,
}

impl AudioTrack {
    pub(super) fn open(
        parameters: av::codec::Parameters,
        base: f64,
        control: Arc<PlayerControl>,
    ) -> Result<Self> {
        let decoder = av::codec::context::Context::from_parameters(parameters)?
            .decoder()
            .audio()?;
        let output = MediaAudioOut::start(MEDIA_AUDIO_RATE)?;
        let current_scale = gain_basis_to_scale(
            control.effective_gain_basis_points(),
            control.focus_muted.load(Ordering::Acquire),
        );
        Ok(Self {
            decoder,
            frame: av::frame::Audio::empty(),
            resampler: None,
            output,
            control,
            current_scale,
            base,
            last_packet_pts: None,
            first_frame_logged: false,
            dropped_logged: false,
        })
    }

    pub(super) fn decode_packet(&mut self, packet: Option<&av::Packet>) -> Result<()> {
        if let Some(pts) = packet
            .and_then(av::Packet::pts)
            .map(|p| p as f64 * self.base)
            && let Some(prev) = self.last_packet_pts.replace(pts)
            && (pts - prev).abs() > 1.0
        {
            tracing::debug!(prev, pts, "mirror audio PTS jump");
        }
        loop {
            let accepted = match send_decoder_packet(&mut self.decoder, packet) {
                Ok(accepted) => accepted,
                Err(av::Error::InvalidData) if packet.is_some() => true,
                Err(err) => return Err(err.into()),
            };
            let mut received = 0;
            loop {
                match self.decoder.receive_frame(&mut self.frame) {
                    Ok(()) => received += 1,
                    Err(av::Error::Eof) => break,
                    Err(av::Error::Other { errno }) if errno == av::util::error::EAGAIN => break,
                    Err(av::Error::InvalidData) => {
                        received += 1;
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                }
                self.push_decoded_frame()?;
            }
            if accepted {
                return Ok(());
            }
            ensure!(received > 0, "audio decoder returned EAGAIN without output");
        }
    }

    fn push_decoded_frame(&mut self) -> Result<()> {
        let layout = if self.frame.channel_layout().is_empty() {
            av::ChannelLayout::default(i32::from(self.frame.channels()).max(1))
        } else {
            self.frame.channel_layout()
        };
        let input_rate = self.frame.rate().max(1);
        let spec = (self.frame.format(), layout, input_rate);
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            tracing::info!(
                format = ?spec.0,
                channels = self.frame.channels(),
                rate = input_rate,
                samples = self.frame.samples(),
                "first decoded mirror audio frame"
            );
        }
        if self.resampler.as_ref().is_none_or(|(s, _)| *s != spec) {
            self.resampler = Some((
                spec,
                av::software::resampling::Context::get(
                    spec.0,
                    spec.1,
                    spec.2,
                    av::format::Sample::I16(av::format::sample::Type::Packed),
                    av::ChannelLayout::STEREO,
                    MEDIA_AUDIO_RATE,
                )?,
            ));
        }
        let out_capacity = ((self.frame.samples() as u64)
            .saturating_mul(u64::from(MEDIA_AUDIO_RATE))
            .div_ceil(u64::from(input_rate)) as usize)
            .saturating_add(64);
        let mut pcm = av::frame::Audio::new(
            av::format::Sample::I16(av::format::sample::Type::Packed),
            out_capacity,
            av::ChannelLayout::STEREO,
        );
        self.resampler
            .as_mut()
            .unwrap()
            .1
            .run(&self.frame, &mut pcm)?;
        let raw = pcm.data(0);
        let byte_len = pcm.samples().saturating_mul(4).min(raw.len());
        let mut samples: Vec<i16> = raw[..byte_len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_ne_bytes([b[0], b[1]]))
            .collect();
        if samples.is_empty() {
            return Ok(());
        }
        let target_scale = gain_basis_to_scale(
            self.control.effective_gain_basis_points(),
            self.control.focus_muted.load(Ordering::Acquire),
        );
        apply_gain_ramp(&mut samples, &mut self.current_scale, target_scale);
        let dropped = self.output.push_pcm(&samples);
        if dropped && !self.dropped_logged {
            self.dropped_logged = true;
            tracing::debug!("mirror audio ring full; discarding oldest PCM to keep live latency");
        }
        self.control
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .audio_output_delay_ms = Some(self.output.delay_ms());
        Ok(())
    }
}

/// Perceptual quadratic volume taper: 100% -> 1.0, 50% -> 0.25 (-12 dB), 0% -> silence.
fn gain_basis_to_scale(gain_basis_points: u32, muted: bool) -> f64 {
    if muted {
        return 0.0;
    }
    let clamped = gain_basis_points.min(10_000);
    if clamped == 0 {
        0.0
    } else if clamped >= 10_000 {
        1.0
    } else {
        let normalized = f64::from(clamped) / 10_000.0;
        normalized * normalized
    }
}

/// Apply volume/mute gain to interleaved stereo S16 PCM with a brief linear ramp.
fn apply_gain_ramp(samples: &mut [i16], current_scale: &mut f64, target_scale: f64) {
    let start_scale = *current_scale;
    let delta = target_scale - start_scale;
    if delta.abs() < 1e-6 {
        *current_scale = target_scale;
        if target_scale <= 0.0 {
            samples.fill(0);
        } else if target_scale < 1.0 {
            for sample in samples {
                *sample = (f64::from(*sample) * target_scale)
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                    as i16;
            }
        }
        return;
    }
    let total_frames = samples.len() / 2;
    let ramp_frames = total_frames.min(GAIN_RAMP_FRAMES);
    for frame in 0..total_frames {
        let scale = if frame < ramp_frames {
            start_scale + delta * ((frame + 1) as f64 / ramp_frames as f64)
        } else {
            target_scale
        };
        let idx = frame * 2;
        samples[idx] = (f64::from(samples[idx]) * scale)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        samples[idx + 1] = (f64::from(samples[idx + 1]) * scale)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    }
    *current_scale = target_scale;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_taper_maps_endpoints_and_midpoint() {
        assert_eq!(gain_basis_to_scale(0, false), 0.0);
        assert_eq!(gain_basis_to_scale(10_000, false), 1.0);
        assert_eq!(gain_basis_to_scale(15_000, false), 1.0);
        assert_eq!(gain_basis_to_scale(10_000, true), 0.0);
        assert!((gain_basis_to_scale(5_000, false) - 0.25).abs() < 1e-9);
    }

    #[test]
    fn gain_ramp_transitions_smoothly_and_reaches_target() {
        let mut samples = vec![10_000i16; 200];
        let mut cur = 1.0;
        apply_gain_ramp(&mut samples, &mut cur, 0.25);
        assert!((cur - 0.25).abs() < 1e-9);
        assert!(samples[0] > 9_000 && samples[0] < 10_000);
        assert_eq!(samples[198], 2_500);
        assert_eq!(samples[199], 2_500);

        apply_gain_ramp(&mut samples, &mut cur, 0.0);
        assert_eq!(cur, 0.0);
        assert_eq!(samples[198], 0);
        assert_eq!(samples[199], 0);
    }

    #[test]
    fn swresample_converts_fltp_to_packed_s16_at_48k_and_44k1() {
        av::init().unwrap();
        for input_rate in [48_000u32, 44_100u32] {
            let mut resampler = av::software::resampling::Context::get(
                av::format::Sample::F32(av::format::sample::Type::Planar),
                av::ChannelLayout::STEREO,
                input_rate,
                av::format::Sample::I16(av::format::sample::Type::Packed),
                av::ChannelLayout::STEREO,
                MEDIA_AUDIO_RATE,
            )
            .unwrap();
            let mut input = av::frame::Audio::new(
                av::format::Sample::F32(av::format::sample::Type::Planar),
                1024,
                av::ChannelLayout::STEREO,
            );
            input.set_rate(input_rate);
            for plane_idx in 0..2 {
                let val: f32 = if plane_idx == 0 { 0.5 } else { -0.5 };
                let bytes = input.data_mut(plane_idx);
                for chunk in bytes[..1024 * 4].as_chunks_mut::<4>().0 {
                    chunk.copy_from_slice(&val.to_ne_bytes());
                }
            }
            let out_capacity = ((1024u64)
                .saturating_mul(u64::from(MEDIA_AUDIO_RATE))
                .div_ceil(u64::from(input_rate)) as usize)
                .saturating_add(64);
            let mut pcm = av::frame::Audio::new(
                av::format::Sample::I16(av::format::sample::Type::Packed),
                out_capacity,
                av::ChannelLayout::STEREO,
            );
            resampler.run(&input, &mut pcm).unwrap();
            let out_samples = pcm.samples();
            if input_rate == MEDIA_AUDIO_RATE {
                assert_eq!(out_samples, 1024);
            } else {
                assert!((1090..=1140).contains(&out_samples));
            }
            let raw = pcm.data(0);
            let samples: Vec<i16> = raw[..out_samples * 4]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_ne_bytes([b[0], b[1]]))
                .collect();
            let mid = (out_samples / 2) * 2;
            assert!((samples[mid] - 16_384).abs() < 200);
            assert!((samples[mid + 1] + 16_384).abs() < 200);
        }
    }
}
