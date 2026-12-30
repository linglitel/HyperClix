//! In-process FFmpeg MediaPlayer reading directly from WFD's bounded byte queue into a latest-frame slot.
mod audio;
mod decode;

use crate::media::{
    MediaStats, PlaybackOptions, VideoFrame,
    wfd::{ByteQueueCloser, ByteQueueReader, WfdControl},
};
use anyhow::{Context, Result};
use ffmpeg_next as av;
use std::{
    io::{self, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};
use tokio::{sync::watch, task::JoinHandle};

pub const DEFAULT_GAIN_BP: u32 = 3_000;
pub const GAIN_MAX_BP: u32 = 10_000;

pub(super) struct PlayerShared {
    pub(super) latest: Option<VideoFrame>,
    pub(super) stats: MediaStats,
    pub(super) next_seq: u64,
}

pub(super) struct PlayerControl {
    pub(super) stopped: AtomicBool,
    muted: AtomicBool,
    gain_bp: AtomicU32,
    audio_updates: watch::Sender<u64>,
    pub(super) focus_muted: AtomicBool,
    pub(super) recovering_video: AtomicBool,
    wfd: Arc<WfdControl>,
    queue: ByteQueueCloser,
    frame_seq: watch::Sender<u64>,
    closed: watch::Sender<bool>,
    pub(super) shared: Mutex<PlayerShared>,
}

impl PlayerControl {
    fn new(wfd: Arc<WfdControl>, queue: ByteQueueCloser) -> Arc<Self> {
        let (frame_seq, _) = watch::channel(0u64);
        let (closed, _) = watch::channel(false);
        let (audio_updates, _) = watch::channel(0u64);
        Arc::new(Self {
            stopped: AtomicBool::new(false),
            muted: AtomicBool::new(true),
            gain_bp: AtomicU32::new(DEFAULT_GAIN_BP),
            audio_updates,
            focus_muted: AtomicBool::new(false),
            recovering_video: AtomicBool::new(false),
            wfd,
            queue,
            frame_seq,
            closed,
            shared: Mutex::new(PlayerShared {
                latest: None,
                stats: MediaStats::default(),
                next_seq: 0,
            }),
        })
    }

    pub(super) fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub(super) fn gain_basis_points(&self) -> u32 {
        self.gain_bp.load(Ordering::Acquire).min(GAIN_MAX_BP)
    }

    pub(super) fn effective_gain_basis_points(&self) -> u32 {
        if self.is_muted() {
            0
        } else {
            self.gain_basis_points()
        }
    }

    pub(super) fn set_gain_basis_points(&self, gain: u32) {
        let clamped = gain.min(GAIN_MAX_BP);
        self.gain_bp.store(clamped, Ordering::Release);
        self.muted.store(clamped == 0, Ordering::Release);
        self.audio_updates.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(super) fn toggle_mute(&self) {
        let next_muted = !self.is_muted();
        if !next_muted && self.gain_basis_points() == 0 {
            self.gain_bp.store(DEFAULT_GAIN_BP, Ordering::Release);
        }
        self.muted.store(next_muted, Ordering::Release);
        self.audio_updates.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(super) fn publish_frame(&self, mut frame: VideoFrame) {
        let seq = {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.next_seq += 1;
            frame.seq = shared.next_seq;
            shared.stats.decoded_frames += 1;
            shared.stats.width = frame.width;
            shared.stats.height = frame.height;
            if shared.latest.replace(frame).is_some() {
                shared.stats.dropped_video_frames += 1;
            }
            shared.next_seq
        };
        let _ = self.frame_seq.send(seq);
    }

    pub(super) fn recover_video(&self, reason: &str) {
        if !self.recovering_video.swap(true, Ordering::AcqRel) {
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stats
                .waiting_for_video_keyframe = true;
            tracing::info!("video recovery active: {reason}");
        }
        self.wfd.request_recovery_keyframe(reason);
    }

    pub(super) fn remind_recovery_keyframe(&self, reason: &str) {
        self.wfd.request_recovery_keyframe(reason);
    }

    pub(super) fn wfd_discontinuity_epoch(&self) -> u64 {
        self.wfd.discontinuity_epoch()
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.queue.close();
        self.wfd.stop();
        self.closed.send_replace(true);
    }

    pub(crate) fn fail(&self, msg: String) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if shared.stats.error.is_none() {
            tracing::warn!("media error: {msg}");
            shared.stats.error = Some(msg);
        }
    }

    pub(super) fn audio_failed(&self, msg: String) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if shared.stats.audio_error.is_none() {
            tracing::debug!("media audio error: {msg}");
            shared.stats.audio_error = Some(msg);
        }
    }
}

pub(crate) struct MediaPlayer {
    control: Arc<PlayerControl>,
    decoder: Mutex<Option<JoinHandle<()>>>,
}

impl MediaPlayer {
    pub(crate) fn start(
        reader: ByteQueueReader,
        hint: &'static str,
        options: PlaybackOptions,
        wfd: Arc<WfdControl>,
    ) -> Self {
        let control = PlayerControl::new(wfd, reader.closer());
        let c = Arc::clone(&control);
        let decoder = tokio::task::spawn_blocking(move || {
            let counting = CountingReader {
                reader,
                control: Arc::clone(&c),
            };
            let result = (|| {
                av::init()?;
                let io = av::format::context::StreamIo::from_read(counting)?;
                let mut dict = av::Dictionary::new();
                let (probesize, analyzeduration) = probe_options(hint, options.audio);
                dict.set("probesize", probesize);
                dict.set("analyzeduration", analyzeduration);
                let cancel = Arc::clone(&c);
                let input = av::format::input_from_stream_with_interrupt(
                    io,
                    Some(hint),
                    Some(dict),
                    move || cancel.stopped.load(Ordering::Acquire),
                )
                .context("open/probe media stream")?;
                decode::decode(input, &options, &c)
            })();
            if let Err(err) = result
                && !c.stopped.load(Ordering::Acquire)
            {
                c.fail(format!("libav: {err:#}"));
            }
            c.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stats
                .finished = true;
            c.closed.send_replace(true);
        });
        Self {
            control,
            decoder: Mutex::new(Some(decoder)),
        }
    }

    pub(super) fn control(&self) -> &Arc<PlayerControl> {
        &self.control
    }

    pub(crate) fn take_frame(&self) -> Option<VideoFrame> {
        let mut shared = self
            .control
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let frame = shared.latest.take();
        if frame.is_some() {
            shared.stats.shown_frames += 1;
        }
        frame
    }

    pub(crate) fn latest_frame(&self) -> Option<VideoFrame> {
        self.control
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest
            .clone()
    }

    pub(crate) fn subscribe_frames(&self) -> watch::Receiver<u64> {
        self.control.frame_seq.subscribe()
    }

    pub(crate) fn subscribe_closed(&self) -> watch::Receiver<bool> {
        self.control.closed.subscribe()
    }

    pub(crate) fn is_closed(&self) -> bool {
        *self.control.closed.borrow()
    }

    pub(crate) fn stats(&self) -> MediaStats {
        let shared = self
            .control
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut stats = shared.stats.clone();
        stats.gain_basis_points = self.control.effective_gain_basis_points();
        stats.focus_muted = self.control.focus_muted.load(Ordering::Acquire);
        stats.has_pending_frame = shared.latest.is_some();
        stats
    }

    pub(crate) fn set_focus_muted(&self, muted: bool) {
        self.control.focus_muted.store(muted, Ordering::Release);
    }

    pub(crate) fn is_muted(&self) -> bool {
        self.control.is_muted()
    }

    pub(crate) fn gain_basis_points(&self) -> u32 {
        self.control.gain_basis_points()
    }

    pub(crate) fn set_gain_basis_points(&self, gain: u32) {
        self.control.set_gain_basis_points(gain);
    }

    pub(crate) fn toggle_mute(&self) {
        self.control.toggle_mute();
    }

    pub(crate) fn subscribe_audio(&self) -> watch::Receiver<u64> {
        self.control.audio_updates.subscribe()
    }

    pub(crate) fn stop(&self) {
        self.control.stop();
    }

    pub(crate) async fn close(&self) -> Result<()> {
        self.stop();
        let task = self
            .decoder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = task {
            task.await?;
        }
        Ok(())
    }
}

impl Drop for MediaPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn probe_options(hint: &str, desktop_audio: bool) -> (&'static str, &'static str) {
    if hint.starts_with("camera.") {
        ("65536", "200000")
    } else if desktop_audio {
        ("1048576", "500000")
    } else {
        ("524288", "500000")
    }
}

struct CountingReader {
    reader: ByteQueueReader,
    control: Arc<PlayerControl>,
}

impl Read for CountingReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.control.stopped.load(Ordering::Acquire) {
            self.reader.close();
            return Ok(0);
        }
        let n = self.reader.read(out)?;
        if n > 0 {
            self.control
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stats
                .received_bytes += n as u64;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::FrameFormat;

    fn frame(pts: f64) -> VideoFrame {
        VideoFrame {
            width: 16,
            height: 16,
            format: FrameFormat::Bgra,
            full_range: true,
            pts_seconds: pts,
            seq: 0,
            data: Arc::new(vec![0; 16 * 16 * 4]),
        }
    }

    #[test]
    fn latest_frame_slot_drops_stale_and_notifies_watchers() {
        let (_w, r) = crate::media::wfd::byte_queue(16);
        let control = PlayerControl::new(WfdControl::new(), r.closer());
        let mut rx = control.frame_seq.subscribe();
        control.publish_frame(frame(1.0));
        control.publish_frame(frame(1.016));
        assert_eq!(*rx.borrow_and_update(), 2);

        let player = MediaPlayer {
            control,
            decoder: Mutex::new(None),
        };
        let got = player.take_frame().expect("newest frame");
        assert!((got.pts_seconds - 1.016).abs() < 1e-6);
        assert_eq!(got.seq, 2);
        let stats = player.stats();
        assert_eq!(stats.decoded_frames, 2);
        assert_eq!(stats.dropped_video_frames, 1);
        assert_eq!(stats.shown_frames, 1);
        assert!(!stats.has_pending_frame);
    }

    fn encode_synthetic_mpegts(width: u32, height: u32, frames: i64) -> Vec<u8> {
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        av::init().unwrap();
        let out = Arc::new(Mutex::new(Vec::new()));
        let io = av::format::context::StreamIo::from_write(SharedBuf(Arc::clone(&out))).unwrap();
        let mut octx = av::format::output_to_stream(io, None, Some("mpegts")).unwrap();
        let codec = av::encoder::find(av::codec::Id::MPEG2VIDEO).expect("mpeg2video encoder");
        let mut enc_ctx = av::codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        enc_ctx.set_width(width);
        enc_ctx.set_height(height);
        enc_ctx.set_format(av::format::Pixel::YUV420P);
        enc_ctx.set_time_base(av::Rational(1, 30));
        enc_ctx.set_frame_rate(Some(av::Rational(30, 1)));
        enc_ctx.set_gop(1);
        let mut encoder = enc_ctx.open_as(codec).unwrap();

        {
            let mut stream = octx.add_stream(codec).unwrap();
            stream.set_parameters(&encoder);
        }
        octx.write_header().unwrap();
        let stream_tb = octx.stream(0).unwrap().time_base();

        let mut pkt = av::Packet::empty();
        for idx in 0..frames {
            let mut frame = av::frame::Video::new(av::format::Pixel::YUV420P, width, height);
            frame.set_pts(Some(idx));
            let stride = frame.stride(0);
            let y_plane = frame.data_mut(0);
            for row in 0..height as usize {
                for col in 0..width as usize {
                    y_plane[row * stride + col] =
                        ((row * 3 + col * 5 + idx as usize * 17) & 0xff) as u8;
                }
            }
            frame.data_mut(1).fill(128);
            frame.data_mut(2).fill(128);
            encoder.send_frame(&frame).unwrap();
            while encoder.receive_packet(&mut pkt).is_ok() {
                pkt.set_stream(0);
                pkt.rescale_ts(av::Rational(1, 30), stream_tb);
                pkt.write_interleaved(&mut octx).unwrap();
            }
        }
        encoder.send_eof().unwrap();
        while encoder.receive_packet(&mut pkt).is_ok() {
            pkt.set_stream(0);
            pkt.rescale_ts(av::Rational(1, 30), stream_tb);
            pkt.write_interleaved(&mut octx).unwrap();
        }
        octx.write_trailer().unwrap();
        drop(octx);
        Arc::try_unwrap(out).unwrap().into_inner().unwrap()
    }

    #[tokio::test]
    async fn media_player_decodes_synthetic_mpegts_to_bgra_and_yuv_frames() {
        let ts = encode_synthetic_mpegts(64, 64, 16);
        assert!(ts.starts_with(&[0x47]) && ts.len() >= 188 * 10);

        for (output_format, expected_len) in [
            (FrameFormat::Bgra, 64 * 64 * 4),
            (FrameFormat::Yuv420p, 64 * 64 * 3 / 2),
        ] {
            let (writer, reader) = crate::media::wfd::byte_queue(1024 * 1024);
            let player = MediaPlayer::start(
                reader,
                "stream.ts",
                PlaybackOptions {
                    hw_decode: false,
                    audio: false,
                    output_format,
                    virtual_camera: None,
                },
                WfdControl::new(),
            );
            let mut frames = player.subscribe_frames();
            assert_eq!(
                writer.push(ts.clone()),
                crate::media::wfd::QueuePush::Pushed
            );
            writer.close();

            if tokio::time::timeout(
                std::time::Duration::from_secs(5),
                frames.wait_for(|&seq| seq > 0),
            )
            .await
            .is_err()
            {
                panic!("player emitted no frame; stats={:?}", player.stats());
            }

            let frame = player.take_frame().expect("decoded frame in slot");
            assert_eq!((frame.width, frame.height), (64, 64));
            assert_eq!(frame.format, output_format);
            assert_eq!(frame.data.len(), expected_len);

            player.close().await.unwrap();
            let stats = player.stats();
            assert!(stats.decoded_frames >= 1);
            assert!(stats.received_bytes > 0);
            assert!(
                stats.error.is_none(),
                "unexpected decode error: {:?}",
                stats.error
            );
        }
    }

    #[test]
    fn screen_audio_control_defaults_muted_at_30_percent_and_isolates_windows() {
        let (_w1, r1) = crate::media::wfd::byte_queue(16);
        let (_w2, r2) = crate::media::wfd::byte_queue(16);
        let p1 = MediaPlayer {
            control: PlayerControl::new(WfdControl::new(), r1.closer()),
            decoder: Mutex::new(None),
        };
        let p2 = MediaPlayer {
            control: PlayerControl::new(WfdControl::new(), r2.closer()),
            decoder: Mutex::new(None),
        };
        let mut rx1 = p1.subscribe_audio();

        assert!(p1.is_muted());
        assert_eq!(p1.gain_basis_points(), DEFAULT_GAIN_BP);
        assert_eq!(p1.stats().gain_basis_points, 0);

        // Unmuting preserves the 30% default gain and leaves other windows untouched.
        p1.toggle_mute();
        assert!(!p1.is_muted());
        assert_eq!(p1.gain_basis_points(), DEFAULT_GAIN_BP);
        assert_eq!(p1.stats().gain_basis_points, DEFAULT_GAIN_BP);
        assert!(*rx1.borrow_and_update() > 0);
        assert!(p2.is_muted());
        assert_eq!(p2.stats().gain_basis_points, 0);

        // Adjusting each window independently does not affect the other.
        p1.set_gain_basis_points(6_000);
        p2.set_gain_basis_points(2_000);
        assert_eq!(p1.stats().gain_basis_points, 6_000);
        assert_eq!(p2.stats().gain_basis_points, 2_000);

        // Dropping gain to 0 mutes; unmuting from 0 restores 30% default.
        p1.set_gain_basis_points(0);
        assert!(p1.is_muted());
        assert_eq!(p1.stats().gain_basis_points, 0);
        assert!(!p2.is_muted());
        assert_eq!(p2.stats().gain_basis_points, 2_000);
        p1.toggle_mute();
        assert!(!p1.is_muted());
        assert_eq!(p1.gain_basis_points(), DEFAULT_GAIN_BP);
    }
}
