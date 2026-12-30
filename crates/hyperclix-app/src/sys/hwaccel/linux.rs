//! Linux VA-API hardware video decoding backend for FFmpeg.
use ffmpeg_next as av;
use std::ffi::CString;

pub(crate) const BACKEND_NAME: &str = "VA-API";

fn render_nodes() -> Vec<(CString, String)> {
    let mut paths: Vec<String> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.starts_with("renderD")
                .then(|| format!("/dev/dri/{name}"))
        })
        .collect();
    paths.sort();
    if paths.is_empty() {
        paths.push("/dev/dri/renderD128".into());
    }
    paths
        .into_iter()
        .filter_map(|p| CString::new(p.as_str()).ok().map(|c| (c, p)))
        .collect()
}

fn create_device() -> Option<(*mut av::ffi::AVBufferRef, String)> {
    for (path, label) in render_nodes() {
        let mut device: *mut av::ffi::AVBufferRef = std::ptr::null_mut();
        let rc = unsafe {
            av::ffi::av_hwdevice_ctx_create(
                &mut device,
                av::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                path.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && !device.is_null() {
            return Some((device, label));
        }
    }
    let mut device: *mut av::ffi::AVBufferRef = std::ptr::null_mut();
    let rc = unsafe {
        av::ffi::av_hwdevice_ctx_create(
            &mut device,
            av::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && !device.is_null() {
        return Some((device, "default DRM node".into()));
    }
    None
}

/// Probe whether Linux VA-API hardware video decoding can be initialized on this host.
pub fn probe() -> Option<String> {
    let _ = av::init();
    let (mut device, label) = create_device()?;
    unsafe {
        av::ffi::av_buffer_unref(&mut device);
    }
    Some(format!("{BACKEND_NAME} ({label})"))
}

unsafe extern "C" fn select_vaapi_format(
    _ctx: *mut av::ffi::AVCodecContext,
    pix_fmts: *const av::ffi::AVPixelFormat,
) -> av::ffi::AVPixelFormat {
    if pix_fmts.is_null() {
        return av::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }
    let mut cur = pix_fmts;
    let first = unsafe { *cur };
    while unsafe { *cur } != av::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
        if unsafe { *cur } == av::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI {
            return av::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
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
        (*raw).get_format = Some(select_vaapi_format);
        av::ffi::av_buffer_unref(&mut hw_dev);
    }
    Some(label)
}

pub(crate) fn is_hw_frame(frame: &av::frame::Video) -> bool {
    frame.format() == av::format::Pixel::VAAPI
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
