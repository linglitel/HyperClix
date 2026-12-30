//! Linux PipeWire virtual camera (`Video/Source`, `media.role=Camera`) output.
use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer},
        utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{Stream, StreamFlags, StreamRc, StreamState},
};
use std::{
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

const NODE_NAME_PREFIX: &str = "hyperclix-camera";

static PW_CAM_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VcamFormat {
    Nv12,
    I420,
}

enum PwCommand {
    Frame,
    Quit,
}

#[derive(Default)]
struct FrameSlot {
    format: Option<VcamFormat>,
    data: Vec<u8>,
}

struct LoopInit {
    display_name: String,
    width: u32,
    height: u32,
    preferred: VcamFormat,
    streaming: Arc<AtomicBool>,
    latest: Arc<Mutex<FrameSlot>>,
    rx: pw::channel::Receiver<PwCommand>,
    ready_tx: mpsc::SyncSender<Result<()>>,
}

pub(crate) struct VirtualCamera {
    width: u32,
    height: u32,
    streaming: Arc<AtomicBool>,
    latest: Arc<Mutex<FrameSlot>>,
    tx: pw::channel::Sender<PwCommand>,
    thread: Option<JoinHandle<()>>,
}

impl VirtualCamera {
    pub(crate) fn new(
        display_name: &str,
        width: u32,
        height: u32,
        preferred: VcamFormat,
    ) -> Result<Self> {
        super::init_pipewire();
        let display_name = display_name.trim().to_owned();
        anyhow::ensure!(
            !display_name.is_empty(),
            "virtual camera name cannot be empty"
        );
        let streaming = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(FrameSlot::default()));
        let (tx, rx) = pw::channel::channel::<PwCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);

        let init = LoopInit {
            display_name,
            width,
            height,
            preferred,
            streaming: Arc::clone(&streaming),
            latest: Arc::clone(&latest),
            rx,
            ready_tx,
        };
        let thread = thread::Builder::new()
            .name("hyperclix-pw-cam".into())
            .spawn(move || run_pw_loop(init))
            .context("spawn PipeWire virtual camera thread")?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                width,
                height,
                streaming,
                latest,
                tx,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!(
                    "PipeWire virtual camera thread exited unexpectedly"
                ))
            }
        }
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn write(&self, format: VcamFormat, packed: &[u8]) {
        if !self.streaming.load(Ordering::Acquire) {
            return;
        }
        {
            let mut slot = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            slot.format = Some(format);
            slot.data.clear();
            slot.data.extend_from_slice(packed);
        }
        let _ = self.tx.send(PwCommand::Frame);
    }
}

impl Drop for VirtualCamera {
    fn drop(&mut self) {
        let _ = self.tx.send(PwCommand::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_pw_loop(init: LoopInit) {
    let streaming = Arc::clone(&init.streaming);
    let ready_tx = init.ready_tx.clone();
    if let Err(err) = run_pw_loop_inner(init) {
        let _ = ready_tx.send(Err(err));
    }
    streaming.store(false, Ordering::Release);
}

fn run_pw_loop_inner(init: LoopInit) -> Result<()> {
    let LoopInit {
        display_name,
        width,
        height,
        preferred,
        streaming,
        latest,
        rx,
        ready_tx,
    } = init;

    let mainloop = pw::main_loop::MainLoopRc::new(None).context("create PipeWire main loop")?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).context("create PipeWire context")?;
    let core = context
        .connect_rc(None)
        .context("connect to PipeWire daemon")?;

    let node_name = format!(
        "{NODE_NAME_PREFIX}-{}",
        PW_CAM_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Source",
        *pw::keys::MEDIA_ROLE => "Camera",
        *pw::keys::MEDIA_CLASS => "Video/Source",
        *pw::keys::NODE_NAME => node_name.as_str(),
        *pw::keys::NODE_DESCRIPTION => display_name.as_str(),
        *pw::keys::MEDIA_NAME => display_name.as_str(),
    };
    let stream =
        StreamRc::new(core, &display_name, props).context("create PipeWire video stream")?;
    let streaming_state = Arc::clone(&streaming);
    let latest_proc = Arc::clone(&latest);

    let _listener = stream
        .add_local_listener_with_user_data(preferred)
        .state_changed(move |_stream, _fmt, old, new| {
            let active = matches!(new, StreamState::Streaming);
            streaming_state.store(active, Ordering::Release);
            tracing::debug!("virtual camera state {old:?} -> {new:?}");
        })
        .param_changed(move |stream, negotiated_fmt, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                return;
            };
            let mut info = VideoInfoRaw::new();
            if info.parse(param).is_err() {
                return;
            }
            let fmt = match info.format() {
                VideoFormat::NV12 => VcamFormat::Nv12,
                VideoFormat::I420 => VcamFormat::I420,
                other => {
                    tracing::warn!("virtual camera negotiated unexpected format {other:?}");
                    return;
                }
            };
            *negotiated_fmt = fmt;
            let buf_bytes = build_buffers_pod(width, height);
            if let Some(pod) = Pod::from_bytes(&buf_bytes)
                && let Err(err) = stream.update_params(&mut [pod])
            {
                tracing::warn!("virtual camera update_params failed: {err}");
            }
        })
        .process(move |stream, negotiated_fmt| {
            fill_next_buffer(stream, width, height, *negotiated_fmt, &latest_proc);
        })
        .register()
        .context("register PipeWire virtual camera listener")?;

    let fmt_bytes = build_enum_format_pod(width, height, preferred);
    let fmt_pod = Pod::from_bytes(&fmt_bytes).context("invalid PipeWire format pod")?;
    stream
        .connect(
            Direction::Output,
            None,
            StreamFlags::DRIVER | StreamFlags::MAP_BUFFERS,
            &mut [fmt_pod],
        )
        .context("connect PipeWire virtual camera stream")?;

    let mainloop_cmd = mainloop.clone();
    let _attached = rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCommand::Frame => {
            let _ = stream.trigger_process();
        }
        PwCommand::Quit => {
            let _ = stream.disconnect();
            mainloop_cmd.quit();
        }
    });

    tracing::info!("virtual camera '{display_name}' ready ({width}x{height})");
    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    tracing::info!("virtual camera '{display_name}' stopped");
    Ok(())
}

fn fill_next_buffer(
    stream: &Stream,
    width: u32,
    height: u32,
    target_format: VcamFormat,
    latest: &Mutex<FrameSlot>,
) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let frame_size = yuv420_frame_size(width, height);
    let written = if let Some(dst) = data.data() {
        let len = frame_size.min(dst.len());
        let slot = latest.lock().unwrap_or_else(|e| e.into_inner());
        match slot.format {
            Some(src_fmt) if !slot.data.is_empty() => write_yuv_frame(
                &mut dst[..len],
                &slot.data,
                src_fmt,
                target_format,
                width,
                height,
            ),
            _ => {
                fill_black_yuv420(&mut dst[..len], width, height);
                len
            }
        }
    } else {
        0
    };
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = width as i32;
    *chunk.size_mut() = written as u32;
}

fn yuv420_frame_size(width: u32, height: u32) -> usize {
    let w = width as usize;
    let h = height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    w * h + cw * ch * 2
}

fn fill_black_yuv420(dst: &mut [u8], width: u32, height: u32) {
    let y_len = ((width as usize) * (height as usize)).min(dst.len());
    dst[..y_len].fill(0);
    dst[y_len..].fill(128);
}

fn write_yuv_frame(
    dst: &mut [u8],
    src: &[u8],
    src_format: VcamFormat,
    dst_format: VcamFormat,
    width: u32,
    height: u32,
) -> usize {
    if src_format == dst_format {
        let len = dst.len().min(src.len());
        dst[..len].copy_from_slice(&src[..len]);
        return len;
    }

    let y_len = (width as usize) * (height as usize);
    let chroma_plane = (width as usize).div_ceil(2) * (height as usize).div_ceil(2);
    let total = y_len + chroma_plane * 2;
    if dst.len() < total || src.len() < total {
        fill_black_yuv420(dst, width, height);
        return dst.len();
    }

    dst[..y_len].copy_from_slice(&src[..y_len]);
    match (src_format, dst_format) {
        (VcamFormat::Nv12, VcamFormat::I420) => {
            let uv = &src[y_len..y_len + chroma_plane * 2];
            let (u_dst, v_dst) = dst[y_len..total].split_at_mut(chroma_plane);
            for (i, &[u, v]) in uv.as_chunks::<2>().0.iter().enumerate() {
                u_dst[i] = u;
                v_dst[i] = v;
            }
        }
        (VcamFormat::I420, VcamFormat::Nv12) => {
            let u_src = &src[y_len..y_len + chroma_plane];
            let v_src = &src[y_len + chroma_plane..total];
            let uv_dst = &mut dst[y_len..total];
            for i in 0..chroma_plane {
                uv_dst[i * 2] = u_src[i];
                uv_dst[i * 2 + 1] = v_src[i];
            }
        }
        _ => unreachable!(),
    }
    total
}

fn build_enum_format_pod(width: u32, height: u32, preferred: VcamFormat) -> Vec<u8> {
    let (default_fmt, alt_fmt) = match preferred {
        VcamFormat::Nv12 => (VideoFormat::NV12, VideoFormat::I420),
        VcamFormat::I420 => (VideoFormat::I420, VideoFormat::NV12),
    };
    let object = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_FORMAT_mediaType,
                Value::Id(spa::utils::Id(spa::sys::SPA_MEDIA_TYPE_video)),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_mediaSubtype,
                Value::Id(spa::utils::Id(spa::sys::SPA_MEDIA_SUBTYPE_raw)),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_format,
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: spa::utils::Id(default_fmt.as_raw()),
                        alternatives: vec![
                            spa::utils::Id(default_fmt.as_raw()),
                            spa::utils::Id(alt_fmt.as_raw()),
                        ],
                    },
                ))),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_size,
                Value::Rectangle(Rectangle { width, height }),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_framerate,
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: 30, denom: 1 },
                        min: Fraction { num: 1, denom: 1 },
                        max: Fraction { num: 60, denom: 1 },
                    },
                ))),
            ),
        ],
    };
    serialize_pod(&Value::Object(object))
}

fn build_buffers_pod(width: u32, height: u32) -> Vec<u8> {
    let size = yuv420_frame_size(width, height) as i32;
    let data_types = (1 << spa::sys::SPA_DATA_MemPtr) | (1 << spa::sys::SPA_DATA_MemFd);
    let object = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_size, Value::Int(size)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_stride, Value::Int(width as i32)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_dataType, Value::Int(data_types)),
        ],
    };
    serialize_pod(&Value::Object(object))
}

fn serialize_pod(value: &Value) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), value)
        .expect("serialize SPA pod")
        .0
        .into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_and_i420_roundtrip_without_swscale() {
        let nv12 = vec![10, 11, 12, 13, 14, 15, 16, 17, 100, 200, 101, 201];
        let mut i420 = vec![0u8; 12];
        let written = write_yuv_frame(&mut i420, &nv12, VcamFormat::Nv12, VcamFormat::I420, 4, 2);
        assert_eq!(written, 12);
        assert_eq!(
            i420,
            vec![10, 11, 12, 13, 14, 15, 16, 17, 100, 101, 200, 201]
        );

        let mut back = vec![0u8; 12];
        let written = write_yuv_frame(&mut back, &i420, VcamFormat::I420, VcamFormat::Nv12, 4, 2);
        assert_eq!(written, 12);
        assert_eq!(back, nv12);
    }

    #[test]
    fn spa_pods_serialize_valid_bytes() {
        let fmt = build_enum_format_pod(1280, 720, VcamFormat::Nv12);
        assert!(!fmt.is_empty());
        assert!(Pod::from_bytes(&fmt).is_some());

        let bufs = build_buffers_pod(1280, 720);
        assert!(!bufs.is_empty());
        assert!(Pod::from_bytes(&bufs).is_some());
    }
}
