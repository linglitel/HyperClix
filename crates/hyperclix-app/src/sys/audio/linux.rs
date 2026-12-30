//! Linux PipeWire audio I/O: stereo media playback and mono duplex voice call streams.
use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
        },
        pod::{Pod, serialize::PodSerializer},
        utils::Direction,
    },
    stream::{Stream, StreamFlags, StreamRc},
};
use std::{
    collections::VecDeque,
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    thread::{self, JoinHandle},
};
use tokio::sync::{mpsc, oneshot};

const MEDIA_CHANNELS: u32 = 2;
const MEDIA_FRAME_BYTES: usize = 4; // stereo S16LE
const CALL_CHANNELS: u32 = 1;

static PW_NODE_SEQ: AtomicU64 = AtomicU64::new(1);

enum LoopCmd {
    Quit,
}

struct StreamSpec {
    thread_name: &'static str,
    stream_name: &'static str,
    node_prefix: &'static str,
    category: &'static str,
    role: &'static str,
    latency: String,
    direction: Direction,
    rate: u32,
    channels: u32,
}

struct PwStream {
    quit_tx: pw::channel::Sender<LoopCmd>,
    thread: Option<JoinHandle<()>>,
    /// Async streams dropped on Tokio workers offload `join()`; sync streams join directly.
    async_drop: bool,
}

impl PwStream {
    fn spawn_sync<F>(spec: StreamSpec, on_process: F) -> Result<Self>
    where
        F: FnMut(&Stream) + Send + 'static,
    {
        super::init_pipewire();
        let (quit_tx, quit_rx) = pw::channel::channel::<LoopCmd>();
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
        let thread = spawn_pw_thread(spec, quit_rx, on_process, move |res| {
            let _ = ready_tx.send(res);
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                quit_tx,
                thread: Some(thread),
                async_drop: false,
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("PipeWire audio thread exited unexpectedly"))
            }
        }
    }

    async fn spawn_async<F>(spec: StreamSpec, on_process: F) -> Result<Self>
    where
        F: FnMut(&Stream) + Send + 'static,
    {
        super::init_pipewire();
        let (quit_tx, quit_rx) = pw::channel::channel::<LoopCmd>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let mut ready_tx = Some(ready_tx);
        let thread = spawn_pw_thread(spec, quit_rx, on_process, move |res| {
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(res);
            }
        })?;
        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                quit_tx,
                thread: Some(thread),
                async_drop: true,
            }),
            Ok(Err(err)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(err)
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(anyhow!("PipeWire audio thread exited unexpectedly"))
            }
        }
    }
}

impl Drop for PwStream {
    fn drop(&mut self) {
        let _ = self.quit_tx.send(LoopCmd::Quit);
        if let Some(handle) = self.thread.take() {
            if self.async_drop
                && let Ok(rt) = tokio::runtime::Handle::try_current()
            {
                rt.spawn_blocking(move || {
                    let _ = handle.join();
                });
            } else {
                let _ = handle.join();
            }
        }
    }
}

fn spawn_pw_thread<F, R>(
    spec: StreamSpec,
    quit_rx: pw::channel::Receiver<LoopCmd>,
    on_process: F,
    mut signal_ready: R,
) -> Result<JoinHandle<()>>
where
    F: FnMut(&Stream) + Send + 'static,
    R: FnMut(Result<()>) + Send + 'static,
{
    let seq = PW_NODE_SEQ.fetch_add(1, Ordering::Relaxed);
    let thread_name = spec.thread_name;
    let node_name = format!("{}-{seq}", spec.node_prefix);
    thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let mut signalled = false;
            let res = run_pw_stream(&spec, &node_name, quit_rx, on_process, || {
                signalled = true;
                signal_ready(Ok(()));
            });
            if let Err(err) = res
                && !signalled
            {
                signal_ready(Err(err));
            }
        })
        .with_context(|| format!("spawn PipeWire thread {thread_name}"))
}

fn run_pw_stream<F, R>(
    spec: &StreamSpec,
    node_name: &str,
    quit_rx: pw::channel::Receiver<LoopCmd>,
    mut on_process: F,
    mut on_ready: R,
) -> Result<()>
where
    F: FnMut(&Stream) + 'static,
    R: FnMut(),
{
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("create PipeWire mainloop")?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).context("create PipeWire context")?;
    let core = context.connect_rc(None).context("connect to PipeWire")?;
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => spec.category,
        *pw::keys::MEDIA_ROLE => spec.role,
        *pw::keys::NODE_NAME => node_name,
        *pw::keys::NODE_LATENCY => spec.latency.as_str(),
    };
    let stream = StreamRc::new(core, spec.stream_name, props)
        .with_context(|| format!("create PipeWire stream {}", spec.stream_name))?;
    let stream_label = spec.stream_name;
    let _listener = stream
        .add_local_listener::<()>()
        .state_changed(move |_, _, old, new| match new {
            pw::stream::StreamState::Error(msg) => {
                tracing::warn!(stream = stream_label, ?old, "PipeWire stream error: {msg}");
            }
            pw::stream::StreamState::Streaming => {
                tracing::debug!(stream = stream_label, "PipeWire stream active");
            }
            _ => {}
        })
        .process(move |stream, _| on_process(stream))
        .register()
        .context("register PipeWire stream listener")?;
    let pod_bytes = build_pcm_format_pod(spec.rate, spec.channels)?;
    let pod = Pod::from_bytes(&pod_bytes).context("invalid PipeWire audio pod")?;
    stream
        .connect(
            spec.direction,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
            &mut [pod],
        )
        .with_context(|| format!("connect PipeWire stream {}", spec.stream_name))?;
    let ml = mainloop.clone();
    let _attached = quit_rx.attach(mainloop.loop_(), move |LoopCmd::Quit| {
        let _ = stream.disconnect();
        ml.quit();
    });
    on_ready();
    mainloop.run();
    Ok(())
}

fn build_pcm_format_pod(rate: u32, channels: u32) -> Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(rate);
    info.set_channels(channels);
    let mut pos = [0u32; pw::spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    if channels == 2 {
        pos[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
        pos[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
        info.set_position(pos);
    } else if channels == 1 {
        pos[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_MONO;
        info.set_position(pos);
    }
    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let mut bytes = Vec::new();
    PodSerializer::serialize(Cursor::new(&mut bytes), &pw::spa::pod::Value::Object(obj))
        .map_err(|err| anyhow!("serialize PipeWire audio format pod: {err:?}"))?;
    Ok(bytes)
}

struct PlaybackRing {
    samples: VecDeque<i16>,
    prebuffer_samples: usize,
    max_samples: usize,
    primed: bool,
}

impl PlaybackRing {
    fn new(prebuffer_samples: usize, max_samples: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(max_samples),
            prebuffer_samples,
            max_samples,
            primed: false,
        }
    }

    fn push(&mut self, incoming: &[i16]) -> bool {
        let mut dropped = false;
        let total = self.samples.len().saturating_add(incoming.len());
        if total > self.max_samples {
            let overflow = (total - self.max_samples).div_ceil(2) * 2;
            let drop_count = overflow.min(self.samples.len()) & !1;
            self.samples.drain(..drop_count);
            dropped = drop_count > 0;
        }
        let allowed = incoming.len().min(self.max_samples) & !1;
        let start = incoming.len() - allowed;
        self.samples.extend(&incoming[start..]);
        if !self.primed && self.samples.len() >= self.prebuffer_samples {
            self.primed = true;
        }
        dropped
    }

    fn drain_into_bytes(&mut self, dst: &mut [u8], max_samples: usize) -> usize {
        let target_samples = (dst.len() / 2).min(max_samples) & !1;
        if target_samples == 0 {
            return 0;
        }
        let target_bytes = target_samples * 2;
        if !self.primed {
            dst[..target_bytes].fill(0);
            return target_bytes;
        }
        let avail = self.samples.len().min(target_samples) & !1;
        for (i, sample) in self.samples.drain(..avail).enumerate() {
            let bytes = sample.to_le_bytes();
            dst[i * 2] = bytes[0];
            dst[i * 2 + 1] = bytes[1];
        }
        if avail < target_samples {
            dst[avail * 2..target_bytes].fill(0);
            if self.samples.is_empty() {
                self.primed = false;
            }
        }
        target_bytes
    }
}

/// PipeWire stereo S16LE playback stream for mirrored desktop/app audio.
pub(crate) struct MediaAudioOut {
    sample_rate: u32,
    ring: Arc<Mutex<PlaybackRing>>,
    _stream: PwStream,
}

impl MediaAudioOut {
    pub(crate) fn start(sample_rate: u32) -> Result<Self> {
        let frames_20ms = (sample_rate / 50).max(1) as usize;
        let chunk_samples = frames_20ms * MEDIA_CHANNELS as usize;
        let prebuffer_samples = chunk_samples * 2; // 40 ms pre-buffer
        let max_samples = chunk_samples * 8; // 160 ms ceiling
        let ring = Arc::new(Mutex::new(PlaybackRing::new(
            prebuffer_samples,
            max_samples,
        )));
        let ring_cb = Arc::clone(&ring);
        let stream = PwStream::spawn_sync(
            StreamSpec {
                thread_name: "hyperclix-media-out",
                stream_name: "HyperClix Mirror Audio",
                node_prefix: "hyperclix-media-playback",
                category: "Playback",
                role: "Multimedia",
                latency: format!("{frames_20ms}/{sample_rate}"),
                direction: Direction::Output,
                rate: sample_rate,
                channels: MEDIA_CHANNELS,
            },
            move |stream| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buffer.requested() as usize;
                let max_samples = if requested > 0 {
                    requested.saturating_mul(MEDIA_CHANNELS as usize)
                } else {
                    chunk_samples
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let written = if let Some(dst) = data.data() {
                    let mut ring = ring_cb.lock().unwrap_or_else(|e| e.into_inner());
                    ring.drain_into_bytes(dst, max_samples)
                } else {
                    0
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = MEDIA_FRAME_BYTES as i32;
                *chunk.size_mut() = written as u32;
            },
        )?;
        Ok(Self {
            sample_rate,
            ring,
            _stream: stream,
        })
    }

    pub(crate) fn push_pcm(&self, samples: &[i16]) -> bool {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(samples)
    }

    pub(crate) fn delay_ms(&self) -> f64 {
        let samples = self
            .ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .samples
            .len();
        (samples / MEDIA_CHANNELS as usize) as f64 / (f64::from(self.sample_rate) / 1000.0)
    }
}

/// PipeWire voice call playback stream (`media.role=Communication`, mono S16LE).
pub(crate) struct CallAudioOut {
    max_buffer_bytes: usize,
    ring: Arc<Mutex<VecDeque<u8>>>,
    _stream: PwStream,
}

impl CallAudioOut {
    pub(crate) async fn start(sample_rate: u32, frame_bytes: usize) -> Result<Self> {
        let max_buffer_bytes = frame_bytes * 8; // ~160 ms ceiling
        let latency_frames = (frame_bytes / 2).max(1);
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(max_buffer_bytes)));
        let ring_cb = Arc::clone(&ring);
        let stream = PwStream::spawn_async(
            StreamSpec {
                thread_name: "hyperclix-call-out",
                stream_name: "HyperClix Call Speaker",
                node_prefix: "hyperclix-call-playback",
                category: "Playback",
                role: "Communication",
                latency: format!("{latency_frames}/{sample_rate}"),
                direction: Direction::Output,
                rate: sample_rate,
                channels: CALL_CHANNELS,
            },
            move |stream| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let written = if let Some(dst) = data.data() {
                    let target = frame_bytes.min(dst.len()) & !1;
                    let mut q = ring_cb.lock().unwrap_or_else(|e| e.into_inner());
                    let avail = q.len().min(target) & !1;
                    for byte in &mut dst[..avail] {
                        *byte = q.pop_front().unwrap_or(0);
                    }
                    dst[avail..target].fill(0);
                    target
                } else {
                    0
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = 2;
                *chunk.size_mut() = written as u32;
            },
        )
        .await?;
        Ok(Self {
            max_buffer_bytes,
            ring,
            _stream: stream,
        })
    }

    pub(crate) fn push_pcm(&self, pcm: &[u8]) {
        let aligned = pcm.len() & !1;
        let mut q = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let total = q.len().saturating_add(aligned);
        if total > self.max_buffer_bytes {
            let overflow = (total - self.max_buffer_bytes).div_ceil(2) * 2;
            let drop_bytes = overflow.min(q.len()) & !1;
            q.drain(..drop_bytes);
        }
        q.extend(&pcm[..aligned]);
    }
}

/// PipeWire voice call microphone capture stream emitting fixed-size mono S16LE frames.
pub(crate) struct CallAudioIn {
    _stream: PwStream,
}

impl CallAudioIn {
    pub(crate) async fn start(
        sample_rate: u32,
        frame_bytes: usize,
        muted: Arc<AtomicBool>,
    ) -> Result<(Self, mpsc::Receiver<Vec<u8>>)> {
        let latency_frames = (frame_bytes / 2).max(1);
        let (frame_tx, frame_rx) = mpsc::channel::<Vec<u8>>(32);
        let mut accum = Vec::with_capacity(frame_bytes * 2);
        let stream = PwStream::spawn_async(
            StreamSpec {
                thread_name: "hyperclix-call-in",
                stream_name: "HyperClix Call Microphone",
                node_prefix: "hyperclix-call-capture",
                category: "Capture",
                role: "Communication",
                latency: format!("{latency_frames}/{sample_rate}"),
                direction: Direction::Input,
                rate: sample_rate,
                channels: CALL_CHANNELS,
            },
            move |stream| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let chunk_off = data.chunk().offset() as usize;
                let chunk_size = data.chunk().size() as usize;
                if let Some(src) = data.data() {
                    let end = (chunk_off + chunk_size).min(src.len());
                    if end > chunk_off {
                        accum.extend_from_slice(&src[chunk_off..end]);
                    }
                }
                while accum.len() >= frame_bytes {
                    let mut frame: Vec<u8> = accum.drain(..frame_bytes).collect();
                    if muted.load(Ordering::Acquire) {
                        frame.fill(0);
                    }
                    let _ = frame_tx.try_send(frame);
                }
            },
        )
        .await?;
        Ok((Self { _stream: stream }, frame_rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_format_pods_serialize_for_media_and_call_rates() {
        for (rate, channels) in [(48_000, MEDIA_CHANNELS), (16_000, CALL_CHANNELS)] {
            let pod = build_pcm_format_pod(rate, channels).unwrap();
            assert!(!pod.is_empty());
            assert!(Pod::from_bytes(&pod).is_some());
        }
    }

    #[test]
    fn playback_ring_prebuffers_and_preserves_stereo_alignment_on_overflow() {
        let mut ring = PlaybackRing::new(6, 6);
        assert!(!ring.push(&[100, -100, 200, -200]));
        let mut out = [0xAAu8; 8];
        assert_eq!(ring.drain_into_bytes(&mut out, 4), 8);
        assert_eq!(out, [0u8; 8]);

        ring.primed = true;
        assert_eq!(ring.drain_into_bytes(&mut out, 4), 8);
        let s0 = i16::from_le_bytes([out[0], out[1]]);
        let s1 = i16::from_le_bytes([out[2], out[3]]);
        assert_eq!((s0, s1), (100, -100));

        assert!(!ring.push(&[1, 2, 3, 4, 5, 6]));
        assert!(ring.push(&[7, 8, 9, 10]));
        assert_eq!(ring.samples.len(), 6);
        assert_eq!(
            ring.samples.iter().copied().collect::<Vec<_>>(),
            vec![5, 6, 7, 8, 9, 10]
        );
    }
}
