//! Windows D3D11VA hardware video decoding backend for FFmpeg.
use ffmpeg_next as av;

pub(crate) const BACKEND_NAME: &str = "D3D11VA";

fn create_device() -> Option<(*mut av::ffi::AVBufferRef, String)> {
    let mut device: *mut av::ffi::AVBufferRef = std::ptr::null_mut();
    let rc = unsafe {
        av::ffi::av_hwdevice_ctx_create(
            &mut device,
            av::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && !device.is_null() {
        return Some((device, "Direct3D 11".into()));
    }
    None
}

/// Probe whether Windows D3D11VA hardware video decoding can be initialized on this host.
pub fn probe() -> Option<String> {
    let _ = av::init();
    let (mut device, label) = create_device()?;
    unsafe {
        av::ffi::av_buffer_unref(&mut device);
    }
    Some(format!("{BACKEND_NAME} ({label})"))
}

unsafe extern "C" fn select_d3d11_format(
    _ctx: *mut av::ffi::AVCodecContext,
    pix_fmts: *const av::ffi::AVPixelFormat,
) -> av::ffi::AVPixelFormat {
    if pix_fmts.is_null() {
        return av::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }
    let mut cur = pix_fmts;
    let first = unsafe { *cur };
    while unsafe { *cur } != av::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
        if unsafe { *cur } == av::ffi::AVPixelFormat::AV_PIX_FMT_D3D11 {
            return av::ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
        }
        cur = unsafe { cur.add(1) };
    }
    first
}

pub(crate) fn attach(context: &mut av::codec::context::Context) -> Option<String> {
    let (mut hw_dev, label) = create_device()?;
    unsafe {
        let raw = context.as_mut_ptr();
        (*raw).hw_device_ctx = av::ffi::av_buffer_ref(hw_dev);
        (*raw).get_format = Some(select_d3d11_format);
        av::ffi::av_buffer_unref(&mut hw_dev);
    }
    Some(label)
}

pub(crate) fn is_hw_frame(frame: &av::frame::Video) -> bool {
    frame.format() == av::format::Pixel::D3D11
}

pub(crate) fn transfer_to_sw(hw: &av::frame::Video, sw: &mut av::frame::Video) -> Result<(), i32> {
    let rc = unsafe {
        av::ffi::av_frame_unref(sw.as_mut_ptr());
        let rc = av::ffi::av_hwframe_transfer_data(sw.as_mut_ptr(), hw.as_ptr(), 0);
        if rc == 0 {
            let _ = av::ffi::av_frame_copy_props(sw.as_mut_ptr(), hw.as_ptr());
        }
        rc
    };
    if rc == 0 { Ok(()) } else { Err(rc) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_completes_safely() {
        let _ = probe();
    }
}
