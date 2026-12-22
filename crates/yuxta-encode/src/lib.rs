//! Low-latency H.264 through FFmpeg's libraries: `h264_vaapi` on the GPU,
//! `libx264` (`ultrafast`, `zerolatency`) when VA-API is missing.
//!
//! No B-frames, one second between keyframes, a one-frame rate-control
//! buffer and a single frame in flight, so every captured frame comes out
//! as one packet before the next one goes in. Output is Annex B with the
//! parameter sets repeated on every keyframe, which a browser's
//! `VideoDecoder` reads without an `avcC` description.

mod gpu;

use std::ffi::{CStr, CString};
use std::ptr;

use anyhow::{Context as _, bail};
use ffmpeg_sys_next as ff;
use yuxta_core::{EncoderBackend, Frame, GpuSurface, Packet, PixelFormat};

/// Which encoder runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Vaapi,
    X264,
}

/// What the encoder is asked for.
#[derive(Clone, Debug)]
pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// VA-API render node.
    pub device: String,
}

/// Default VA-API render node.
pub const DEFAULT_DEVICE: &str = "/dev/dri/renderD128";
/// Microseconds per second: packet timestamps are in microseconds.
const US: i32 = 1_000_000;
/// Size of the luma thumbnail each picture is compared by, to tell a real
/// change from a compositor redrawing the same pixels.
const THUMB_W: usize = 64;
const THUMB_H: usize = 40;
/// Luma steps a thumbnail pixel may move by and still count as unchanged.
const THUMB_NOISE: u8 = 2;
/// A picture changed a lot when at least one thumbnail pixel in this many
/// moved: a window, a scroll or a page, not a cursor or a typed letter,
/// which a frame's bits already draw sharply.
const THUMB_BIG_CHANGE: usize = 100;

fn check(code: i32, what: &str) -> anyhow::Result<i32> {
    if code >= 0 {
        return Ok(code);
    }
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: av_strerror writes a NUL-terminated string into the buffer it is given.
    unsafe { ff::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    // SAFETY: the buffer is NUL-terminated (zeroed, and av_strerror terminates it).
    let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    bail!("{what}: {msg}")
}

fn set(dict: &mut *mut ff::AVDictionary, key: &str, value: &str) -> anyhow::Result<()> {
    let (k, v) = (CString::new(key)?, CString::new(value)?);
    // SAFETY: av_dict_set copies both strings.
    check(unsafe { ff::av_dict_set(dict, k.as_ptr(), v.as_ptr(), 0) }, "setting an encoder option")?;
    Ok(())
}

fn source_format(format: PixelFormat) -> ff::AVPixelFormat {
    match format {
        PixelFormat::Xrgb8888 => ff::AVPixelFormat::AV_PIX_FMT_BGR0,
        PixelFormat::Argb8888 => ff::AVPixelFormat::AV_PIX_FMT_BGRA,
        PixelFormat::Xbgr8888 => ff::AVPixelFormat::AV_PIX_FMT_RGB0,
        PixelFormat::Abgr8888 => ff::AVPixelFormat::AV_PIX_FMT_RGBA,
    }
}

/// An open H.264 encoder.
pub struct H264 {
    kind: Kind,
    ctx: *mut ff::AVCodecContext,
    device: *mut ff::AVBufferRef,
    hw_frames: *mut ff::AVBufferRef,
    /// The converted picture (NV12 for VA-API, YUV 4:2:0 for x264).
    picture: *mut ff::AVFrame,
    packet: *mut ff::AVPacket,
    sws: *mut ff::SwsContext,
    sws_from: Option<(ff::AVPixelFormat, i32, i32)>,
    keyframe_next: bool,
    /// The zero-copy path, once [`H264::gpu_surfaces`] set it up.
    gpu: Option<gpu::Gpu>,
    /// The last picture's thumbnail, and whether it differed a lot from the one before.
    thumb: Vec<u8>,
    changed_a_lot: bool,
}

// SAFETY: the encoder owns every FFmpeg object it points to and is only used from one thread at a time.
unsafe impl Send for H264 {}

impl H264 {
    /// VA-API when it opens, else x264.
    pub fn open_best(settings: &Settings) -> anyhow::Result<Self> {
        match Self::open(Kind::Vaapi, settings) {
            Ok(e) => Ok(e),
            Err(vaapi) => Self::open(Kind::X264, settings).with_context(|| format!("VA-API failed ({vaapi:#}), and so did the x264 fallback")),
        }
    }

    pub fn open(kind: Kind, s: &Settings) -> anyhow::Result<Self> {
        let mut e = Self {
            kind,
            ctx: ptr::null_mut(),
            device: ptr::null_mut(),
            hw_frames: ptr::null_mut(),
            picture: ptr::null_mut(),
            packet: ptr::null_mut(),
            sws: ptr::null_mut(),
            sws_from: None,
            keyframe_next: true,
            gpu: None,
            thumb: Vec::new(),
            changed_a_lot: true,
        };
        // SAFETY: every pointer is checked after allocation, and Drop frees whatever was set.
        unsafe { e.init(s)? };
        Ok(e)
    }

    unsafe fn init(&mut self, s: &Settings) -> anyhow::Result<()> {
        let (w, h) = (i32::try_from(s.width)?, i32::try_from(s.height)?);
        let fps = i32::try_from(s.fps)?;
        let bitrate = i64::from(s.bitrate_kbps) * 1000;
        let name = CString::new(match self.kind {
            Kind::Vaapi => "h264_vaapi",
            Kind::X264 => "libx264",
        })?;
        unsafe {
            ff::av_log_set_level(ff::AV_LOG_ERROR);
            let codec = ff::avcodec_find_encoder_by_name(name.as_ptr());
            if codec.is_null() {
                bail!("FFmpeg was built without {}", name.to_string_lossy());
            }
            self.ctx = ff::avcodec_alloc_context3(codec);
            self.packet = ff::av_packet_alloc();
            self.picture = ff::av_frame_alloc();
            if self.ctx.is_null() || self.packet.is_null() || self.picture.is_null() {
                bail!("out of memory opening the encoder");
            }
            let c = &mut *self.ctx;
            c.width = w;
            c.height = h;
            c.time_base = ff::AVRational { num: 1, den: US };
            c.framerate = ff::AVRational { num: fps, den: 1 };
            c.bit_rate = bitrate;
            c.rc_max_rate = bitrate;
            c.rc_buffer_size = i32::try_from(bitrate / i64::from(fps)).unwrap_or(i32::MAX);
            c.gop_size = fps;
            c.max_b_frames = 0;
            c.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            // Said in the stream, so the browser decodes the colors the way they were encoded.
            c.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            c.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            c.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            c.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            let mut opts: *mut ff::AVDictionary = ptr::null_mut();
            let picture_format = match self.kind {
                Kind::Vaapi => {
                    let device = CString::new(s.device.as_str())?;
                    check(
                        ff::av_hwdevice_ctx_create(&mut self.device, ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, device.as_ptr(), ptr::null_mut(), 0),
                        "opening the VA-API device",
                    )?;
                    self.hw_frames = ff::av_hwframe_ctx_alloc(self.device);
                    if self.hw_frames.is_null() {
                        bail!("out of memory allocating VA-API frames");
                    }
                    let frames = &mut *((*self.hw_frames).data as *mut ff::AVHWFramesContext);
                    frames.format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
                    frames.sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
                    frames.width = w;
                    frames.height = h;
                    frames.initial_pool_size = 4;
                    check(ff::av_hwframe_ctx_init(self.hw_frames), "creating VA-API frames")?;
                    c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
                    c.hw_frames_ctx = ff::av_buffer_ref(self.hw_frames);
                    set(&mut opts, "rc_mode", "CBR")?;
                    set(&mut opts, "async_depth", "1")?;
                    set(&mut opts, "profile", "main")?;
                    ff::AVPixelFormat::AV_PIX_FMT_NV12
                }
                Kind::X264 => {
                    c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_YUV420P;
                    set(&mut opts, "preset", "ultrafast")?;
                    set(&mut opts, "tune", "zerolatency")?;
                    set(&mut opts, "profile", "main")?;
                    ff::AVPixelFormat::AV_PIX_FMT_YUV420P
                }
            };
            let opened = ff::avcodec_open2(self.ctx, codec, &mut opts);
            ff::av_dict_free(&mut opts);
            check(opened, "opening the encoder")?;
            let p = &mut *self.picture;
            p.format = picture_format as i32;
            p.width = w;
            p.height = h;
            check(ff::av_frame_get_buffer(self.picture, 0), "allocating the picture")?;
        }
        Ok(())
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Sets up the zero-copy path: `count` surfaces on the GPU, in the
    /// compositor's `fourcc`, for [`H264::encode_surface`]. VA-API only.
    pub fn gpu_surfaces(&mut self, fourcc: u32, count: usize) -> anyhow::Result<Vec<GpuSurface>> {
        if self.kind != Kind::Vaapi {
            bail!("only VA-API encodes straight from GPU surfaces");
        }
        // SAFETY: reading the size of our own open encoder.
        let (w, h) = unsafe { ((*self.ctx).width as u32, (*self.ctx).height as u32) };
        self.gpu = None;
        // SAFETY: the device stays open for as long as the encoder, which owns the result.
        let (gpu, surfaces) = unsafe { gpu::Gpu::new(self.device, fourcc, w, h, count)? };
        self.gpu = Some(gpu);
        Ok(surfaces)
    }

    /// Encodes GPU surface `index` once the compositor has copied a frame
    /// into it.
    pub fn encode_surface(&mut self, index: usize, presented_us: u64) -> anyhow::Result<Option<Packet>> {
        let pts = i64::try_from(presented_us)?;
        let gpu = self.gpu.as_mut().context("the GPU path is not set up")?;
        // SAFETY: the converted frame is ours until the next conversion, and the encoder takes its own reference.
        unsafe {
            gpu.convert(index, pts)?;
            let out = gpu.out;
            let thumb = std::mem::take(&mut gpu.thumb);
            self.compare(thumb.iter().copied());
            if let Some(gpu) = self.gpu.as_mut() {
                gpu.thumb = thumb;
            }
            (*out).pts = pts;
            (*out).pict_type = self.next_picture_type();
            check(ff::avcodec_send_frame(self.ctx, out), "encoding")?;
            self.receive()
        }
    }

    /// Whether the last picture encoded differed a lot from the one before it.
    pub fn changed_a_lot(&self) -> bool {
        self.changed_a_lot
    }

    fn compare(&mut self, thumb: impl ExactSizeIterator<Item = u8> + Clone) {
        let moved = thumb.clone().zip(&self.thumb).filter(|(a, b)| a.abs_diff(**b) > THUMB_NOISE).count();
        self.changed_a_lot = self.thumb.len() != thumb.len() || moved * THUMB_BIG_CHANGE >= thumb.len();
        self.thumb.clear();
        self.thumb.extend(thumb);
    }

    fn next_picture_type(&mut self) -> ff::AVPictureType {
        if std::mem::take(&mut self.keyframe_next) { ff::AVPictureType::AV_PICTURE_TYPE_I } else { ff::AVPictureType::AV_PICTURE_TYPE_NONE }
    }

    /// Collects what the encoder has ready: one packet per frame sent.
    unsafe fn receive(&mut self) -> anyhow::Result<Option<Packet>> {
        let mut out: Option<Packet> = None;
        // SAFETY: the packet is ours, and each one received is unreferenced before the next.
        unsafe {
            loop {
                let r = ff::avcodec_receive_packet(self.ctx, self.packet);
                if r == ff::AVERROR(ff::EAGAIN) || r == ff::AVERROR_EOF {
                    break;
                }
                check(r, "reading an encoded packet")?;
                let p = &*self.packet;
                let data = std::slice::from_raw_parts(p.data, usize::try_from(p.size)?);
                match &mut out {
                    // More than one packet for one frame: keep them together.
                    Some(prev) => prev.data.extend_from_slice(data),
                    None => {
                        out = Some(Packet {
                            data: data.to_vec(),
                            keyframe: p.flags & ff::AV_PKT_FLAG_KEY != 0,
                            presented_us: u64::try_from(p.pts).unwrap_or_default(),
                            refine: false,
                        })
                    }
                }
                ff::av_packet_unref(self.packet);
            }
        }
        Ok(out)
    }

    /// Converts `frame` into the picture, in place.
    unsafe fn convert(&mut self, frame: &Frame<'_>) -> anyhow::Result<()> {
        unsafe {
            let from = source_format(frame.format);
            let (w, h) = (i32::try_from(frame.width)?, i32::try_from(frame.height)?);
            let stride = i32::try_from(frame.stride)?;
            anyhow::ensure!(
                w > 0 && h > 0 && w <= stride / 4 && frame.data.len() / frame.height as usize >= frame.stride as usize,
                "invalid frame dimensions or stride"
            );
            let source = (from, w, h);
            if self.sws_from != Some(source) {
                self.sws_from = None;
                ff::sws_freeContext(self.sws);
                let p = &*self.picture;
                // SAFETY: an AVFrame's format is always a valid AVPixelFormat.
                let to: ff::AVPixelFormat = std::mem::transmute(p.format);
                self.sws = ff::sws_getContext(
                    w,
                    h,
                    from,
                    p.width,
                    p.height,
                    to,
                    // Stable libswscale ABI across the macro to enum transition in FFmpeg.
                    if (w, h) == (p.width, p.height) {
                        0x10 /* SWS_POINT */
                    } else {
                        2 /* SWS_BILINEAR */
                    },
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                );
                if self.sws.is_null() {
                    bail!("cannot convert {from:?} pictures");
                }
                let bt709 = ff::sws_getCoefficients(ff::SWS_CS_ITU709);
                ff::sws_setColorspaceDetails(self.sws, bt709, 1, bt709, 0, 0, 1 << 16, 1 << 16);
                self.sws_from = Some(source);
            }
            check(ff::av_frame_make_writable(self.picture), "reusing the picture")?;
            let src = [frame.data.as_ptr(), ptr::null(), ptr::null(), ptr::null()];
            let src_stride = [stride, 0, 0, 0];
            let p = &*self.picture;
            let rows = ff::sws_scale(self.sws, src.as_ptr(), src_stride.as_ptr(), 0, h, p.data.as_ptr(), p.linesize.as_ptr());
            anyhow::ensure!(rows == p.height, "converted {rows} rows, expected {}", p.height);
        }
        Ok(())
    }
}

impl EncoderBackend for H264 {
    fn encode(&mut self, frame: Frame<'_>) -> anyhow::Result<Option<Packet>> {
        // SAFETY: all pointers were set up by `init`, and the frames sent are owned here.
        unsafe {
            self.convert(&frame)?;
            let p = &*self.picture;
            let (w, h, stride, luma) = (p.width as usize, p.height as usize, p.linesize[0] as usize, p.data[0]);
            self.compare((0..THUMB_W * THUMB_H).map(|n| *luma.add((n / THUMB_W * h / THUMB_H) * stride + (n % THUMB_W) * w / THUMB_W)));
            let pts = i64::try_from(frame.presented_us)?;
            let pict_type = self.next_picture_type();
            let sent = match self.kind {
                Kind::Vaapi => {
                    let mut hw = ff::av_frame_alloc();
                    if hw.is_null() {
                        bail!("out of memory");
                    }
                    let r = (|| {
                        check(ff::av_hwframe_get_buffer(self.hw_frames, hw, 0), "getting a VA-API surface")?;
                        check(ff::av_hwframe_transfer_data(hw, self.picture, 0), "uploading the picture")?;
                        (*hw).pts = pts;
                        (*hw).pict_type = pict_type;
                        check(ff::avcodec_send_frame(self.ctx, hw), "encoding")
                    })();
                    ff::av_frame_free(&mut hw);
                    r
                }
                Kind::X264 => {
                    (*self.picture).pts = pts;
                    (*self.picture).pict_type = pict_type;
                    check(ff::avcodec_send_frame(self.ctx, self.picture), "encoding")
                }
            };
            sent?;
            self.receive()
        }
    }

    fn request_keyframe(&mut self) {
        self.keyframe_next = true;
    }
}

impl Drop for H264 {
    fn drop(&mut self) {
        // SAFETY: each free function accepts null and nulls the pointer it is given.
        unsafe {
            self.gpu = None;
            ff::sws_freeContext(self.sws);
            ff::av_frame_free(&mut self.picture);
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_buffer_unref(&mut self.hw_frames);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32, shift: u32) -> Vec<u8> {
        (0..w * h).flat_map(|i| [((i + shift) % 256) as u8, ((i / w) % 256) as u8, 128, 255]).collect()
    }

    fn encodes_every_frame_at_once(kind: Kind) {
        let s = Settings { width: 320, height: 240, fps: 30, bitrate_kbps: 1000, device: DEFAULT_DEVICE.into() };
        let mut e = match H264::open(kind, &s) {
            Ok(e) => e,
            Err(err) => {
                eprintln!("skipping {kind:?}: {err:#}");
                return;
            }
        };
        for n in 0..10u32 {
            let data = gradient(320, 240, n * 7);
            let packet =
                e.encode(Frame { width: 320, height: 240, stride: 320 * 4, format: PixelFormat::Xrgb8888, data: &data, presented_us: u64::from(n) * 33_333 });
            let packet = packet.unwrap().unwrap_or_else(|| panic!("{kind:?}: frame {n} gave no packet right away"));
            assert_eq!(packet.keyframe, n == 0, "{kind:?}: only the first frame is a keyframe");
            assert_eq!(packet.presented_us, u64::from(n) * 33_333);
            if n == 0 {
                assert!(packet.data.starts_with(&[0, 0, 0, 1]) || packet.data.starts_with(&[0, 0, 1]), "Annex B start code");
            }
        }
        e.request_keyframe();
        let data = gradient(320, 240, 99);
        let p =
            e.encode(Frame { width: 320, height: 240, stride: 320 * 4, format: PixelFormat::Xrgb8888, data: &data, presented_us: 400_000 }).unwrap().unwrap();
        assert!(p.keyframe, "{kind:?}: a requested keyframe comes next");
        assert!(e.changed_a_lot(), "{kind:?}: a new gradient is a big change");
        e.encode(Frame { width: 320, height: 240, stride: 320 * 4, format: PixelFormat::Xrgb8888, data: &data, presented_us: 433_333 }).unwrap();
        assert!(!e.changed_a_lot(), "{kind:?}: the same picture again is no change");
    }

    #[test]
    fn scales_changing_sources_and_rejects_short_rows() {
        let s = Settings { width: 320, height: 240, fps: 30, bitrate_kbps: 1000, device: DEFAULT_DEVICE.into() };
        let Ok(mut encoder) = H264::open(Kind::X264, &s) else { return };
        let data = gradient(640, 480, 0);
        for (n, width) in [640, 320, 641].into_iter().enumerate() {
            let result =
                encoder.encode(Frame { width, height: 480, stride: 640 * 4, format: PixelFormat::Xrgb8888, data: &data, presented_us: n as u64 * 33333 });
            if width > 640 {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().is_some());
            }
        }
    }

    #[test]
    fn x264_encodes_every_frame_at_once() {
        encodes_every_frame_at_once(Kind::X264);
    }

    #[test]
    fn vaapi_encodes_straight_from_shared_gpu_surfaces() {
        if !std::path::Path::new(DEFAULT_DEVICE).exists() {
            eprintln!("skipped: no GPU render node at {DEFAULT_DEVICE}");
            return;
        }
        let s = Settings { width: 320, height: 240, fps: 30, bitrate_kbps: 1000, device: DEFAULT_DEVICE.into() };
        // A render node may belong to a driver without VA-API (e.g. NVIDIA).
        // Probe the device separately so encoder or surface failures still fail this test.
        let path = CString::new(DEFAULT_DEVICE).unwrap();
        let mut device = ptr::null_mut();
        // SAFETY: the path lives through the call, and we release the returned reference.
        unsafe {
            let result = ff::av_hwdevice_ctx_create(&mut device, ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, path.as_ptr(), ptr::null_mut(), 0);
            ff::av_buffer_unref(&mut device);
            if result < 0 {
                eprintln!("skipped: VA-API unavailable on {DEFAULT_DEVICE} ({result})");
                return;
            }
        }
        let mut e = H264::open(Kind::Vaapi, &s).unwrap();
        let surfaces = e.gpu_surfaces(u32::from_le_bytes(*b"XR24"), 3).unwrap();
        assert_eq!(surfaces.len(), 3);
        for g in &surfaces {
            assert_eq!((g.width, g.height, g.fourcc), (320, 240, u32::from_le_bytes(*b"XR24")));
            assert!(g.stride >= 320 * 4);
        }
        for n in 0..6u64 {
            let p = e.encode_surface(n as usize % 3, n * 33_333).unwrap().unwrap_or_else(|| panic!("surface frame {n} gave no packet right away"));
            assert_eq!(p.keyframe, n == 0);
            assert_eq!(p.presented_us, n * 33_333);
        }
        e.request_keyframe();
        assert!(e.encode_surface(0, 300_000).unwrap().unwrap().keyframe);
        e.encode_surface(0, 333_333).unwrap();
        assert!(!e.changed_a_lot(), "the same surface again is no change");
    }

    #[test]
    fn vaapi_encodes_every_frame_at_once() {
        if !std::path::Path::new(DEFAULT_DEVICE).exists() {
            eprintln!("skipped: no GPU render node at {DEFAULT_DEVICE}");
            return;
        }
        encodes_every_frame_at_once(Kind::Vaapi);
    }
}
