//! Windows virtual camera backend placeholder (scheduled for Stage 5C).
use anyhow::{Result, bail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VcamFormat {
    Nv12,
    I420,
}

pub(crate) struct VirtualCamera;

impl VirtualCamera {
    pub(crate) fn new(
        _display_name: &str,
        _width: u32,
        _height: u32,
        _preferred: VcamFormat,
    ) -> Result<Self> {
        bail!("Windows virtual camera requires Stage 5C Media Foundation support")
    }

    pub(crate) fn width(&self) -> u32 {
        0
    }

    pub(crate) fn height(&self) -> u32 {
        0
    }

    pub(crate) fn write(&self, _format: VcamFormat, _packed: &[u8]) {}
}
