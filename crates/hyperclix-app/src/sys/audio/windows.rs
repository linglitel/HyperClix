//! Windows WASAPI audio backend placeholder (scheduled for Stage 5C).
use anyhow::{Result, bail};
use std::sync::{Arc, atomic::AtomicBool};
use tokio::sync::mpsc;

pub(crate) struct MediaAudioOut;

impl MediaAudioOut {
    pub(crate) fn start(_sample_rate: u32) -> Result<Self> {
        bail!("Windows WASAPI mirror audio playback is not yet implemented (Stage 5C)")
    }

    pub(crate) fn push_pcm(&self, _samples: &[i16]) -> bool {
        false
    }

    pub(crate) fn delay_ms(&self) -> f64 {
        0.0
    }
}

pub(crate) struct CallAudioOut;

impl CallAudioOut {
    pub(crate) async fn start(_sample_rate: u32, _frame_bytes: usize) -> Result<Self> {
        bail!("Windows WASAPI call speaker output is not yet implemented (Stage 5C)")
    }

    pub(crate) fn push_pcm(&self, _pcm: &[u8]) {}
}

pub(crate) struct CallAudioIn;

impl CallAudioIn {
    pub(crate) async fn start(
        _sample_rate: u32,
        _frame_bytes: usize,
        _muted: Arc<AtomicBool>,
    ) -> Result<(Self, mpsc::Receiver<Vec<u8>>)> {
        bail!("Windows WASAPI call microphone capture is not yet implemented (Stage 5C)")
    }
}
