use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use crate::vprintln;
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use anyhow::{anyhow, Result};

// Speed table (must match ui::control_bar::SPEEDS).
const SPEEDS: [f32; 5] = [1.0, 2.0 / 3.0, 0.5, 1.0 / 3.0, 0.25];

/// Number of shared BGRA textures: one being displayed, one ready to display
/// (or still being read by Vulkan), and one being written by the decoder.
const GPU_BUFFERS: usize = 3;

/// Exclusive use of one of the shared GPU textures.  Only its holder may read or
/// write that texture; dropping it makes the texture available to the decoder
/// again.  Whoever read the texture must keep this until the GPU is done.
#[derive(Debug)]
pub struct GpuSlot {
    pub index: usize,
    free: Arc<Mutex<Vec<usize>>>,
}

impl Drop for GpuSlot {
    fn drop(&mut self) {
        self.free.lock().unwrap().push(self.index);
    }
}

/// Pixel format carried by a `VideoFrame`.
#[derive(Debug)]
pub enum VideoFormat {
    /// Tightly packed BGRA, `width × height × 4` bytes.
    Bgra,
    /// Raw NV12 from the decoder.
    /// `stride`    – bytes per row (≥ width, due to decoder alignment padding).
    /// `uv_offset` – byte offset from `data[0]` to the first UV byte.
    ///               This is `coded_height × stride`, which may be larger than
    ///               `display_height × stride` when the codec pads height to a
    ///               block boundary (e.g. H.264 pads 1080 → 1088).
    Nv12 { stride: usize, uv_offset: usize },
    /// Frame is already on the GPU, completely written, in the shared BGRA
    /// texture that the slot identifies.  `data` is empty.
    GpuReady(GpuSlot),
}

/// A decoded video frame.
pub struct VideoFrame {
    pub data:   Vec<u8>,
    pub format: VideoFormat,
}

/// Opens a video file and decodes it on a background thread via Windows Media Foundation.
/// The latest decoded frame is available via `take_frame()`.
pub struct VideoDecoder {
    latest: Arc<Mutex<Option<VideoFrame>>>,
    /// Current presentation timestamp in microseconds, updated by the decode thread.
    pub current_pts_us: Arc<AtomicU64>,
    /// Duration of the video in microseconds (0 if not known).
    pub duration_us: u64,
    /// True when the decoder outputs NV12 frames (GPU colour conversion).
    /// False when it outputs BGRA (already converted on the CPU).
    pub is_nv12: bool,
    /// When `true` the decode thread pauses between frames.
    pub paused: Arc<AtomicBool>,
    /// Index into `SPEEDS` (0 = 1×, 4 = ¼×).
    pub speed_index: Arc<AtomicU32>,
    /// Loop state: 0 = off, 1 = start set, 2 = active (start + end set).
    pub loop_state: Arc<AtomicU8>,
    pub loop_start_us: Arc<AtomicU64>,
    pub loop_end_us: Arc<AtomicU64>,
    /// Write a microsecond target here to request a seek.
    pub seek_request: Arc<Mutex<Option<u64>>>,
    /// Audio seek target in microseconds; u64::MAX means no seek pending.
    pub audio_seek: Arc<AtomicU64>,
    /// Incremented on every seek so the cpal callback flushes stale buffered audio.
    pub audio_flush_gen: Arc<AtomicU64>,
    pub width: u32,
    pub height: u32,
    /// NT handles for the D3D11-shared BGRA output textures, indexed by
    /// `GpuSlot::index`, or None if the GPU path is unavailable.  Import into
    /// Vulkan via `VideoTexture::new_gpu`.
    pub gpu_bgra_handles: Option<Vec<OwnedHandle>>,
    /// Set to `true` to signal both decode threads to exit.
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    audio_thread: Option<thread::JoinHandle<()>>,
    _audio_player: Option<crate::audio::AudioPlayer>,
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Detach threads rather than joining: ReadSample() and MFShutdown() can
        // block for hundreds of ms (or indefinitely on some drivers), which would
        // freeze the window during close.  Both threads hold their own Arc refs to
        // all shared state so they continue running safely until they next check
        // `stop`.  The audio thread exits when `_audio_player` (and thus audio_rx)
        // drops below, causing its channel send to return Disconnected.
        drop(self.thread.take());
        drop(self.audio_thread.take());
    }
}

impl VideoDecoder {
    pub fn open(source: String) -> Result<Self> {

        // init message: (width, height, duration_us, is_nv12, gpu_bgra_handles)
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(u32, u32, u64, bool, Option<Vec<OwnedHandle>>)>>();
        let latest: Arc<Mutex<Option<VideoFrame>>> = Arc::new(Mutex::new(None));
        let latest_clone = Arc::clone(&latest);
        let current_pts_us  = Arc::new(AtomicU64::new(0));
        let paused          = Arc::new(AtomicBool::new(false));
        let speed_index     = Arc::new(AtomicU32::new(0));
        let loop_state      = Arc::new(AtomicU8::new(0));
        let loop_start_us   = Arc::new(AtomicU64::new(0));
        let loop_end_us     = Arc::new(AtomicU64::new(0));
        let seek_request    = Arc::new(Mutex::new(None::<u64>));
        let audio_seek      = Arc::new(AtomicU64::new(u64::MAX));
        let audio_flush_gen = Arc::new(AtomicU64::new(0));
        let audio_started   = Arc::new(AtomicBool::new(false));
        let stop            = Arc::new(AtomicBool::new(false));

        // Bounded channel: ~2 seconds of float32 stereo audio at 48 kHz.
        let (audio_tx, audio_rx) =
            std::sync::mpsc::sync_channel::<f32>(48_000 * 2 * 2);
        let (audio_fmt_tx, audio_fmt_rx) =
            std::sync::mpsc::channel::<Option<(u32, u16)>>();

        let pts_c        = Arc::clone(&current_pts_us);
        let pau_c        = Arc::clone(&paused);
        let spd_c        = Arc::clone(&speed_index);
        let lps_c        = Arc::clone(&loop_state);
        let lps_start_c  = Arc::clone(&loop_start_us);
        let lps_end_c    = Arc::clone(&loop_end_us);
        let seek_c       = Arc::clone(&seek_request);
        let vid_audio_seek    = Arc::clone(&audio_seek);
        let vid_audio_flush   = Arc::clone(&audio_flush_gen);
        let vid_audio_started = Arc::clone(&audio_started);

        // Clone source string before moving it into the video thread.
        let audio_source    = source.clone();
        let audio_paused    = Arc::clone(&paused);
        let audio_speed     = Arc::clone(&speed_index);
        let audio_seek_c    = Arc::clone(&audio_seek);
        let audio_flush_c   = Arc::clone(&audio_flush_gen);
        let stop_video      = Arc::clone(&stop);
        let stop_audio      = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || {
                decode_thread(
                    source, init_tx, latest_clone,
                    pts_c, pau_c, spd_c,
                    lps_c, lps_start_c, lps_end_c, seek_c,
                    vid_audio_seek, vid_audio_flush, vid_audio_started, stop_video,
                )
            })?;

        let audio_handle = thread::Builder::new()
            .name("audio-decode".into())
            .spawn(move || {
                audio_decode_thread(
                    audio_source, audio_fmt_tx, audio_tx,
                    audio_paused, audio_speed, audio_seek_c, audio_flush_c, stop_audio,
                )
            })?;

        let (width, height, duration_us, is_nv12, gpu_bgra_handles) = init_rx
            .recv()
            .map_err(|_| anyhow!("Decoder thread exited before sending init result"))??;

        // Wait up to 5 s for the audio thread to report its format (or None = no audio).
        let audio_player = audio_fmt_rx
            .recv_timeout(Duration::from_secs(5))
            .ok()
            .flatten()
            .and_then(|(sr, ch)| {
                crate::audio::AudioPlayer::start(
                    audio_rx, sr, ch,
                    Arc::clone(&paused),
                    Arc::clone(&speed_index),
                    Arc::clone(&audio_flush_gen),
                    Arc::clone(&audio_started),
                    Arc::clone(&current_pts_us),
                )
            });

        Ok(Self {
            latest,
            current_pts_us,
            duration_us,
            is_nv12,
            paused,
            speed_index,
            loop_state,
            loop_start_us,
            loop_end_us,
            seek_request,
            audio_seek,
            audio_flush_gen,
            width,
            height,
            gpu_bgra_handles,
            stop,
            thread: Some(handle),
            audio_thread: Some(audio_handle),
            _audio_player: audio_player,
        })
    }

    /// Take the latest decoded frame, leaving the slot empty.
    /// Returns `None` if no new frame has arrived since the last call.
    pub fn take_frame(&self) -> Option<VideoFrame> {
        self.latest.lock().unwrap().take()
    }
}

// ── background decode thread ───────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn decode_thread(
    source: String,
    init_tx: std::sync::mpsc::Sender<Result<(u32, u32, u64, bool, Option<Vec<OwnedHandle>>)>>,
    latest: Arc<Mutex<Option<VideoFrame>>>,
    current_pts_us:  Arc<AtomicU64>,
    paused:          Arc<AtomicBool>,
    speed_index:     Arc<AtomicU32>,
    loop_state:      Arc<AtomicU8>,
    loop_start_us:   Arc<AtomicU64>,
    loop_end_us:     Arc<AtomicU64>,
    seek_request:    Arc<Mutex<Option<u64>>>,
    audio_seek:      Arc<AtomicU64>,
    audio_flush_gen: Arc<AtomicU64>,
    audio_started:   Arc<AtomicBool>,
    stop:            Arc<AtomicBool>,
) {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::*;

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        const MF_VER: u32 = 0x0002_0070;
        // 0 = MFSTARTUP_FULL — initialises networking so http(s):// URLs work.
        if let Err(e) = MFStartup(MF_VER, 0) {
            let _ = init_tx.send(Err(anyhow!("MFStartup failed: {e}")));
            CoUninitialize();
            return;
        }

        match open_and_decode(
            source, init_tx, &latest,
            &current_pts_us, &paused, &speed_index,
            &loop_state, &loop_start_us, &loop_end_us, &seek_request,
            &audio_seek, &audio_flush_gen, &audio_started, &stop,
        ) {
            Ok(()) => {}
            Err(e) => eprintln!("Video decoder error: {e}"),
        }

        let _ = MFShutdown();
        CoUninitialize();
    }
}

// ── D3D11 device manager for hardware-accelerated decode ──────────────────

/// Media Foundation device manager, plus the D3D11 device and context behind it.
type D3d = (
    windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager,
    windows::Win32::Graphics::Direct3D11::ID3D11Device,
    windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
);

/// Create a D3D11 device (with video support), wrap it in an
/// `IMFDXGIDeviceManager`, and return all three.  The device and context
/// are used both by MF for hardware decode and by D3d11VpState for the
/// GPU NV12→BGRA video-processor pass.
fn create_d3d11_for_decode() -> Result<D3d> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, ID3D11Device,
        ID3D11DeviceContext, ID3D11Multithread,
    };
    use windows::Win32::Media::MediaFoundation::{
        IMFDXGIDeviceManager, MFCreateDXGIDeviceManager,
    };
    use windows::core::Interface as _;

    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        ).map_err(|e| anyhow!("D3D11CreateDevice: {e}"))?;
        let device  = device.unwrap();
        let context = context.unwrap();

        // Required: enable multithreaded protection on the device before
        // passing it to MF, which calls it from its own internal threads.
        let mt: ID3D11Multithread = device.cast()
            .map_err(|e| anyhow!("ID3D11Multithread: {e}"))?;
        let _ = mt.SetMultithreadProtected(true);

        let mut reset_token: u32 = 0;
        let mut mgr: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr)
            .map_err(|e| anyhow!("MFCreateDXGIDeviceManager: {e}"))?;
        let mgr = mgr.unwrap();

        mgr.ResetDevice(&device, reset_token)
            .map_err(|e| anyhow!("IMFDXGIDeviceManager::ResetDevice: {e}"))?;

        Ok((mgr, device, context))
    }
}

/// Whether the GPU driver has a hardware decoder for `codec` (a FourCC) at the
/// given bit depth.  Returns `None` for codecs we have no profile for.
fn driver_can_decode(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    codec: &str,
    is_10bit: bool,
) -> Option<bool> {
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P010};
    use windows::core::Interface as _;

    let profile = match (codec, is_10bit) {
        ("HEVC" | "HEVS" | "H265", false) => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
        ("HEVC" | "HEVS" | "H265", true)  => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10,
        ("AV01", _)                       => D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
        ("H264", false)                   => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        _ => return None,
    };
    let format = if is_10bit { DXGI_FORMAT_P010 } else { DXGI_FORMAT_NV12 };
    let video_device: ID3D11VideoDevice = device.cast().ok()?;
    // Fails with E_INVALIDARG when the driver doesn't know the profile at all.
    Some(unsafe { video_device.CheckVideoDecoderFormat(&profile, format) }
        .is_ok_and(|b| b.as_bool()))
}

/// Whether an MP4 AV1 stream is 10-bit (or deeper), read from the `av1C` box
/// in its sample description.  MF exposes no bit depth for AV1, and nothing at
/// all for MKV/WebM, where this returns false.
fn av1_is_10bit(media_type: &windows::Win32::Media::MediaFoundation::IMFMediaType) -> bool {
    use windows::Win32::Media::MediaFoundation::MF_MT_MPEG4_SAMPLE_DESCRIPTION;

    let mut stsd = unsafe {
        let Ok(len) = media_type.GetBlobSize(&MF_MT_MPEG4_SAMPLE_DESCRIPTION) else { return false };
        vec![0u8; len as usize]
    };
    if unsafe { media_type.GetBlob(&MF_MT_MPEG4_SAMPLE_DESCRIPTION, &mut stsd, None) }.is_err() {
        return false;
    }
    // av1C payload: marker/version, profile/level, then a flags byte whose
    // 0x40 bit is high_bitdepth.
    stsd.windows(4)
        .position(|w| w == b"av1C")
        .and_then(|i| stsd.get(i + 6))
        .is_some_and(|flags| flags & 0x40 != 0)
}

// ── D3D11 video-processor state ────────────────────────────────────────────

/// How many frames to decode ahead of the one being shown.
///
/// Decoding runs on the GPU after `ReadSample` returns, and some frames (keyframes
/// above all) take longer than the time between frames.  Starting early hides that;
/// otherwise they arrive late, together with the next one, and one is never shown.
const READ_AHEAD: usize = 3;

/// While decoding from a keyframe to the target of a seek, show the keyframe if it
/// is more than this far before the target.  Any closer and the wait is short.
const SEEK_PREVIEW_MIN_US: u64 = 500_000;

/// What one `ReadSample` call returned.
#[derive(Default)]
struct ReadResult {
    flags: u32,
    timestamp: i64,
    sample: Option<windows::Win32::Media::MediaFoundation::IMFSample>,
}

/// Call `ReadSample` until `queue` holds `count` results or the stream has ended.
/// Returns `false` if reading failed.
fn read_until(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
    stream: u32,
    queue: &mut VecDeque<ReadResult>,
    count: usize,
) -> bool {
    // Reading past the end of the stream is unreliable, so stop there.
    while queue.len() < count && !queue.back().is_some_and(|r| r.flags & 0x04 != 0) {
        let mut r = ReadResult::default();
        let result = unsafe {
            reader.ReadSample(
                stream,
                0,
                None,
                Some(&mut r.flags as *mut u32 as *mut _),
                Some(&mut r.timestamp),
                Some(&mut r.sample),
            )
        };
        if let Err(e) = result {
            eprintln!("Video: ReadSample error {e} (flags={:#010x})", r.flags);
            return false;
        }
        if r.flags & 0x01 != 0 {
            eprintln!("Video: MF_SOURCE_READERF_ERROR");
            return false;
        }
        queue.push_back(r);
    }
    true
}

/// How the YUV values of a video map to RGB.
#[derive(Clone, Copy, Debug)]
struct YuvColor {
    /// Luma uses 0–255 instead of 16–235.
    full_range: bool,
    /// BT.709 matrix instead of BT.601.
    bt709: bool,
}

/// Read the colour description of the video stream.  What the decoder outputs wins
/// over what the file says; unlabelled video is taken as limited range, BT.601 for
/// SD and BT.709 for anything larger.
unsafe fn query_yuv_color(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
    stream: u32,
    height: u32,
) -> YuvColor {
    use windows::Win32::Media::MediaFoundation::*;
    let types = unsafe {
        [reader.GetCurrentMediaType(stream).ok(), reader.GetNativeMediaType(stream, 0).ok()]
    };
    let get = |key| {
        types.iter().flatten()
            .filter_map(|t| unsafe { t.GetUINT32(key) }.ok())
            .find(|&v| v != 0) // 0 = unknown
    };
    let range  = get(&MF_MT_VIDEO_NOMINAL_RANGE);
    let matrix = get(&MF_MT_YUV_MATRIX);
    let color = YuvColor {
        full_range: range == Some(MFNominalRange_0_255.0 as u32),
        bt709: matrix.map_or(height >= 720, |m| m != MFVideoTransferMatrix_BT601.0 as u32),
    };
    vprintln!("Video: range={range:?} matrix={matrix:?} → {color:?}");
    color
}

/// GPU-side NV12→BGRA converter using the D3D11 Video Processor API.
///
/// One of these is created per decode session (after dimensions are known).
/// `process_frame` is called for every displayed video frame.  It replaces
/// the CPU `Lock2DSize + memcpy` path with a GPU-only blit (~0.1 ms).
struct D3d11VpState {
    video_device:  windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice,
    video_context: windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    enumerator:    windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorEnumerator,
    processor:     windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor,
    /// One view per shared BGRA texture, indexed by `GpuSlot::index`.  The views
    /// keep the textures alive.
    output_views:  Vec<windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorOutputView>,
    /// Indices of the shared textures nobody is using.
    free_slots:    Arc<Mutex<Vec<usize>>>,
    /// 1×1 CPU-readable texture used to tell when a blit has really finished.
    probe_tex:     windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    d3d_context:   windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    /// Whether the driver has a decoder for this codec (`None` = unknown).
    can_decode: Option<bool>,
    /// Whether the decode path (hardware/software) has been logged yet.
    logged_decode_path: std::cell::Cell<bool>,
}

impl D3d11VpState {
    /// Set up the video processor and create the shared BGRA output textures.
    /// Returns the state and the NT handles for Vulkan import.
    fn new(
        device:  &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
        width: u32,
        height: u32,
        color: YuvColor,
        can_decode: Option<bool>,
    ) -> Result<(Self, Vec<OwnedHandle>)> {
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        use windows::core::Interface as _;

        unsafe {
            // QI for D3D11 video interfaces.
            let video_device: ID3D11VideoDevice = device.cast()
                .map_err(|e| anyhow!("ID3D11VideoDevice: {e}"))?;
            let video_context: ID3D11VideoContext = context.cast()
                .map_err(|e| anyhow!("ID3D11VideoContext: {e}"))?;

            // Create video processor enumerator for this video size.
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate:  DXGI_RATIONAL { Numerator: 60000, Denominator: 1001 },
                InputWidth:  width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60000, Denominator: 1001 },
                OutputWidth:  width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| anyhow!("CreateVideoProcessorEnumerator: {e}"))?;

            let processor = video_device.CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| anyhow!("CreateVideoProcessor: {e}"))?;

            // Without these the driver may output RGB as 16–235, which looks washed out.
            // Bits: 1 = RGB is 16–235, 2 = BT.709, 4–5 = nominal range (1: 16–235, 2: 0–255).
            let nominal = |full: bool| if full { 2 << 4 } else { 1 << 4 };
            let input  = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (color.bt709 as u32) << 2 | nominal(color.full_range),
            };
            let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: nominal(true) };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &output);

            // Shared BGRA output textures (D3D11 + Vulkan share via NT handle).
            let bgra_desc = D3D11_TEXTURE2D_DESC {
                Width:     width,
                Height:    height,
                MipLevels: 1,
                ArraySize: 1,
                Format:    DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage:     D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0
                            | D3D11_RESOURCE_MISC_SHARED.0) as u32,
            };
            // Video processor output view for each BGRA texture.
            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_views = Vec::with_capacity(GPU_BUFFERS);
            let mut handles      = Vec::with_capacity(GPU_BUFFERS);
            for _ in 0..GPU_BUFFERS {
                let mut bgra_tex_opt = None;
                device.CreateTexture2D(&bgra_desc, None, Some(&mut bgra_tex_opt))
                    .map_err(|e| anyhow!("CreateTexture2D (BGRA shared): {e}"))?;
                let bgra_tex: ID3D11Texture2D = bgra_tex_opt.unwrap();

                let mut output_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
                video_device
                    .CreateVideoProcessorOutputView(
                        &bgra_tex, &enumerator, &out_view_desc,
                        Some(&mut output_view_opt),
                    )
                    .map_err(|e| anyhow!("CreateVideoProcessorOutputView: {e}"))?;
                output_views.push(output_view_opt.unwrap());

                // Export the BGRA texture as an NT handle for Vulkan to import.
                let dxgi_res: IDXGIResource1 = bgra_tex.cast()
                    .map_err(|e| anyhow!("IDXGIResource1 cast: {e}"))?;
                // 0x10000000 = GENERIC_ALL (read + write)
                let handle = dxgi_res
                    .CreateSharedHandle(None, 0x10000000u32, windows::core::PCWSTR::null())
                    .map_err(|e| anyhow!("CreateSharedHandle: {e}"))?;
                // Importing doesn't take ownership, and an open handle keeps the
                // texture's memory allocated, so make sure it gets closed.
                handles.push(OwnedHandle::from_raw_handle(handle.0));
            }

            let probe_desc = D3D11_TEXTURE2D_DESC {
                Width:  1,
                Height: 1,
                Usage:  D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..bgra_desc
            };
            let mut probe_opt = None;
            device.CreateTexture2D(&probe_desc, None, Some(&mut probe_opt))
                .map_err(|e| anyhow!("CreateTexture2D (probe): {e}"))?;

            vprintln!("Video: D3D11VP GPU path enabled ({GPU_BUFFERS} × {width}×{height} BGRA shared handles)");

            Ok((Self {
                video_device,
                video_context,
                enumerator,
                processor,
                output_views,
                free_slots: Arc::new(Mutex::new((0..GPU_BUFFERS).collect())),
                probe_tex: probe_opt.unwrap(),
                d3d_context: context.clone(),
                can_decode,
                logged_decode_path: std::cell::Cell::new(false),
            }, handles))
        }
    }

    /// Get a shared texture nobody is using.  If they are all busy, wait briefly
    /// for Vulkan to finish with one, then give up on the frame in `latest` that
    /// the app never picked up.  Returns `None` if nothing frees up in time.
    /// Adds frames given up to `skipped`.
    fn acquire_slot(
        &self,
        latest: &Mutex<Option<VideoFrame>>,
        stop: &AtomicBool,
        skipped: &mut u64,
    ) -> Option<GpuSlot> {
        let start = Instant::now();
        loop {
            // Separate statement so the lock isn't held below.
            let index = self.free_slots.lock().unwrap().pop();
            if let Some(index) = index {
                return Some(GpuSlot { index, free: Arc::clone(&self.free_slots) });
            }
            let waited = start.elapsed();
            if waited > Duration::from_millis(100) || stop.load(Ordering::Relaxed) {
                *skipped += 1;
                return None;
            }
            if waited > Duration::from_millis(5) && latest.lock().unwrap().take().is_some() {
                *skipped += 1;
            }
            thread::sleep(Duration::from_micros(500));
        }
    }

    /// Block until the GPU has finished the last `process_frame` blit.
    ///
    /// This waits for the pixel that `process_frame` copied out of the result.
    /// Don't use a D3D11 event query instead.  In testing (NVIDIA, 8K HEVC) it
    /// let unfinished frames through while the decoder was still catching up
    /// after opening or looping, and they were displayed torn.
    fn wait_for_gpu(&self) -> Result<()> {
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;

        let start = Instant::now();
        loop {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let result = unsafe {
                self.d3d_context.Map(
                    &self.probe_tex, 0, D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped),
                )
            };
            match result {
                Ok(()) => {
                    unsafe { self.d3d_context.Unmap(&self.probe_tex, 0) };
                    return Ok(());
                }
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => {}
                Err(e) => return Err(anyhow!("Map (blit done): {e}")),
            }
            if start.elapsed() > Duration::from_secs(5) {
                return Err(anyhow!("GPU did not finish converting a frame within 5 s"));
            }
            thread::sleep(Duration::from_micros(200));
        }
    }

    /// Submit the GPU NV12/P010→BGRA blit for `sample` into `slot`'s texture.
    /// The texture isn't ready to read until `wait_for_gpu` returns.
    fn process_frame(
        &self,
        slot: &GpuSlot,
        sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    ) -> Result<()> {
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Media::MediaFoundation::IMFDXGIBuffer;
        use windows::core::Interface as _;

        unsafe {
            let buf = sample.GetBufferByIndex(0)
                .map_err(|e| anyhow!("GetBufferByIndex (VP): {e}"))?;
            let dxgi_buf: IMFDXGIBuffer = buf.cast()
                .map_err(|e| anyhow!("IMFDXGIBuffer cast: {e}"))?;
            let nv12_tex: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D = {
                use windows::core::Interface as _;
                let mut ptr: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D> = None;
                dxgi_buf.GetResource(
                    &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D::IID,
                    &mut ptr as *mut Option<_> as *mut *mut _,
                ).map_err(|e| anyhow!("IMFDXGIBuffer::GetResource: {e}"))?;
                ptr.ok_or_else(|| anyhow!("IMFDXGIBuffer::GetResource returned null"))?
            };
            let array_slice = dxgi_buf.GetSubresourceIndex()
                .map_err(|e| anyhow!("GetSubresourceIndex: {e}"))?;

            // MF falls back to software decode silently.  Hardware decoders output
            // textures created with the DECODER bind flag, but Microsoft's software
            // AV1 decoder sets it too, so also check what the driver supports.
            if !self.logged_decode_path.replace(true) {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                nv12_tex.GetDesc(&mut desc);
                let hw = desc.BindFlags & D3D11_BIND_DECODER.0 as u32 != 0
                    && self.can_decode != Some(false);
                vprintln!("Video: decoding in {}", if hw { "HARDWARE" } else { "SOFTWARE" });
            }

            // Input view for the NV12/P010 decode output surface.
            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0, // implied from texture format
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice:   0,
                        ArraySlice: array_slice,
                    },
                },
            };
            let mut input_view_opt: Option<ID3D11VideoProcessorInputView> = None;
            self.video_device
                .CreateVideoProcessorInputView(
                    &nv12_tex, &self.enumerator, &in_view_desc,
                    Some(&mut input_view_opt),
                )
                .map_err(|e| anyhow!("CreateVideoProcessorInputView: {e}"))?;
            let input_view = input_view_opt.unwrap();

            // Blit NV12 → shared BGRA (GPU-only, ~0.1 ms).
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: windows::core::BOOL(1),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces:       std::ptr::null_mut(),
                pInputSurface:        std::mem::ManuallyDrop::new(Some(input_view)),
                ppFutureSurfaces:     std::ptr::null_mut(),
                ppPastSurfacesRight:  std::ptr::null_mut(),
                pInputSurfaceRight:   std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let blt = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_views[slot.index],
                0,
                std::slice::from_ref(&stream),
            );
            // The struct holds the view in a ManuallyDrop; release it or every
            // frame leaks a view that keeps its decoder texture alive.
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            blt.map_err(|e| anyhow!("VideoProcessorBlt: {e}"))?;

            // Copy one pixel of the result for `wait_for_gpu` to wait on.
            let output = self.output_views[slot.index].GetResource()
                .map_err(|e| anyhow!("GetResource (blit output): {e}"))?;
            let pixel = D3D11_BOX { left: 0, top: 0, front: 0, right: 1, bottom: 1, back: 1 };
            self.d3d_context.CopySubresourceRegion(
                &self.probe_tex, 0, 0, 0, 0, &output, 0, Some(&pixel),
            );
            // Submit now so the GPU works while this thread sleeps for pacing.
            self.d3d_context.Flush();
        }
        Ok(())
    }
}

// ── what pixel format the source reader is delivering ─────────────────────

#[derive(Copy, Clone, PartialEq, Debug)]
enum DecodeFmt {
    Bgra,
    Nv12,
    /// 10-bit 4:2:0.  Only requested when the D3D11 video processor is available
    /// to convert it; there is no CPU path for this format.
    P010,
    Yuy2,
}

// ── seek helper ────────────────────────────────────────────────────────────

/// Seek the reader to `target_us` microseconds.
unsafe fn seek_reader_to(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
    target_us: u64,
) {
    use std::mem::ManuallyDrop;
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Variant::VT_I8;

    let target_100ns = (target_us * 10) as i64;
    let pv = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: target_100ns },
            }),
        },
    };

    let guid_null = windows::core::GUID::default();
    unsafe {
        if let Err(e) = reader.SetCurrentPosition(&guid_null, &pv) {
            eprintln!("Seek failed: {e}");
        }
    }
}

// ── duration query ─────────────────────────────────────────────────────────

unsafe fn query_duration_us(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
) -> u64 {
    use windows::Win32::Media::MediaFoundation::MF_PD_DURATION;
    use windows::Win32::System::Variant::VT_UI8;

    // MF_SOURCE_READER_MEDIASOURCE = 0xFFFF_FFFF
    let Ok(pv) = (unsafe { reader.GetPresentationAttribute(0xFFFF_FFFF, &MF_PD_DURATION) }) else {
        return 0;
    };

    unsafe {
        let inner = &pv.Anonymous.Anonymous;
        if inner.vt == VT_UI8 {
            inner.Anonymous.uhVal / 10 // 100-ns → µs
        } else {
            0
        }
    }
}

// ── main decode function ───────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn open_and_decode(
    source: String,
    init_tx: std::sync::mpsc::Sender<Result<(u32, u32, u64, bool, Option<Vec<OwnedHandle>>)>>,
    latest: &Arc<Mutex<Option<VideoFrame>>>,
    current_pts_us:  &Arc<AtomicU64>,
    paused:          &Arc<AtomicBool>,
    speed_index:     &Arc<AtomicU32>,
    loop_state:      &Arc<AtomicU8>,
    loop_start_us:   &Arc<AtomicU64>,
    loop_end_us:     &Arc<AtomicU64>,
    seek_request:    &Arc<Mutex<Option<u64>>>,
    audio_seek:      &Arc<AtomicU64>,
    audio_flush_gen: &Arc<AtomicU64>,
    audio_started:   &Arc<AtomicBool>,
    stop:            &Arc<AtomicBool>,
) -> Result<()> {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::core::PCWSTR;

    const FIRST_VIDEO: u32 = 0xFFFF_FFFC;
    const ALL_STREAMS: u32 = 0xFFFF_FFFE;

    // MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS: use hardware MFTs (encoders/decoders).
    // NOTE: hardware VIDEO DECODE (DXVA2/D3D11VA) also requires MF_SOURCE_READER_D3D_MANAGER;
    // without a D3D device manager MF silently falls back to software decode.
    const MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS: windows::core::GUID = windows::core::GUID {
        data1: 0xa9cbbea3, data2: 0xd63a, data3: 0x4440,
        data4: [0x8d, 0x47, 0x46, 0x8d, 0x4e, 0x7e, 0xa6, 0xd7],
    };

    // Wide-string URL/path — built once, reused on each loop iteration.
    let wide: Vec<u16> = if source.starts_with("http://") || source.starts_with("https://") {
        source.encode_utf16().chain([0u16]).collect()
    } else {
        use std::os::windows::ffi::OsStrExt;
        std::path::Path::new(&source).as_os_str().encode_wide().chain([0u16]).collect()
    };
    let url = PCWSTR(wide.as_ptr());

    /// Open a fresh IMFSourceReader for the given URL, configured for video decode.
    /// Returns (reader, format, width, height, duration_us, driver_can_decode).
    fn open_reader(
        url: PCWSTR,
        source: &str,
        mf_hw_guid: &windows::core::GUID,
        first_video: u32,
        all_streams: u32,
        d3d: Option<&D3d>,
        allow_p010: bool,
    ) -> Result<(IMFSourceReader, DecodeFmt, u32, u32, u64, Option<bool>)> {
        use windows::Win32::Media::MediaFoundation::*;
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 3)
                .map_err(|e| anyhow!("MFCreateAttributes failed: {e}"))?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(mf_hw_guid, 1).ok();

            if let Some((mgr, _, _)) = d3d {
                attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, mgr).ok();
                vprintln!("Video: D3D11 device manager attached");
            } else {
                vprintln!("Video: D3D11 device manager unavailable, falling back to software decode");
            }

            let reader: IMFSourceReader = MFCreateSourceReaderFromURL(url, Some(&attrs))
                .map_err(|e| anyhow!("Open '{source:?}' failed: {e}"))?;

            reader.SetStreamSelection(all_streams, false).ok();
            reader.SetStreamSelection(first_video, true).ok();

            // Validate native dimensions.
            let native_type: IMFMediaType = reader
                .GetNativeMediaType(first_video, 0)
                .map_err(|e| anyhow!("GetNativeMediaType failed: {e}"))?;
            let native_frame_size = native_type
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(|e| anyhow!("GetUINT64(MF_MT_FRAME_SIZE) failed: {e}"))?;
            if native_frame_size == 0
                || (native_frame_size >> 32) == 0
                || (native_frame_size & 0xFFFF_FFFF) == 0
            {
                return Err(anyhow!("Video has zero-size dimensions"));
            }

            let native_w = (native_frame_size >> 32) as u32;
            let native_h = (native_frame_size & 0xFFFF_FFFF) as u32;

            // Log the video codec so we can diagnose hardware-decode availability.
            let video_codec = native_type.GetGUID(&MF_MT_SUBTYPE).ok();
            let codec_name = video_codec.as_ref().map(|g| {
                let tag = g.data1;
                // FourCC is stored in data1 as little-endian bytes.
                let b = tag.to_le_bytes();
                if b.iter().all(|&c| c.is_ascii_graphic()) {
                    format!("{}", std::str::from_utf8(&b).unwrap_or("????"))
                } else {
                    format!("{g:?}")
                }
            }).unwrap_or_else(|| "unknown".into());
            let fps_num = native_type.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let fps = if fps_num >> 32 > 0 { (fps_num >> 32) as f64 / (fps_num & 0xFFFF_FFFF).max(1) as f64 } else { 0.0 };
            vprintln!("Video native: {native_w}×{native_h}  codec={codec_name}  fps={fps:.3}");

            // Hardware decoders only output 10-bit video as P010.  Asking for NV12
            // makes MF silently fall back to its (very slow) software decoder.
            // VP9 isn't listed: its decoder switches to P010 by itself.
            let is_10bit = match codec_name.as_str() {
                // Profile 2 is Main10.
                "HEVC" | "HEVS" | "H265" =>
                    native_type.GetUINT32(&MF_MT_VIDEO_PROFILE).unwrap_or(0) == 2,
                "AV01" => av1_is_10bit(&native_type),
                _ => false,
            };
            let can_decode = d3d.and_then(|(_, dev, _)| driver_can_decode(dev, &codec_name, is_10bit));
            vprintln!("Video: 10-bit detected={is_10bit}  GPU driver can decode={can_decode:?}");
            // In software NV12 is faster, so only ask for P010 when hardware can use it.
            let prefer_p010 = is_10bit && allow_p010 && can_decode == Some(true);

            let fmt = try_set_output_format(&reader, first_video, prefer_p010)?;

            let out_type: IMFMediaType = reader
                .GetCurrentMediaType(first_video)
                .map_err(|e| anyhow!("GetCurrentMediaType failed: {e}"))?;
            let fs = out_type
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(|e| anyhow!("GetUINT64(MF_MT_FRAME_SIZE) output type failed: {e}"))?;
            let width  = (fs >> 32) as u32;
            let height = (fs & 0xFFFF_FFFF) as u32;

            vprintln!("Video: {width}x{height} (output), format: {fmt:?}");

            let duration_us = query_duration_us(&reader);

            Ok((reader, fmt, width, height, duration_us, can_decode))
        }
    }

    // ── D3D11 device + VP setup ───────────────────────────────────────────────
    let d3d = create_d3d11_for_decode().ok();

    // ── first open: send init message ────────────────────────────────────────
    let mut allow_p010 = true;
    let (mut reader, mut fmt, width, height, duration_us, can_decode) =
        match open_reader(url, &source, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                          FIRST_VIDEO, ALL_STREAMS, d3d.as_ref(), allow_p010) {
            Ok(r) => r,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return Ok(());
            }
        };

    // Set up GPU YUV→BGRA video processor if D3D11 is available and decode is NV12/P010.
    let vp = if matches!(fmt, DecodeFmt::Nv12 | DecodeFmt::P010) {
        if let Some((_, ref dev, ref ctx)) = d3d {
            let color = unsafe { query_yuv_color(&reader, FIRST_VIDEO, height) };
            match D3d11VpState::new(dev, ctx, width, height, color, can_decode) {
                Ok((vp, handles)) => {
                    let _ = init_tx.send(Ok((width, height, duration_us, false, Some(handles))));
                    Some(vp)
                }
                Err(e) => {
                    eprintln!("Video: D3D11VP setup failed ({e}), using CPU path");
                    // The CPU path can't read P010, so reopen without it.
                    if fmt == DecodeFmt::P010 {
                        allow_p010 = false;
                        match open_reader(url, &source, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                                          FIRST_VIDEO, ALL_STREAMS, d3d.as_ref(), allow_p010) {
                            Ok((new_reader, new_fmt, ..)) => {
                                reader = new_reader;
                                fmt    = new_fmt;
                            }
                            Err(e) => {
                                let _ = init_tx.send(Err(e));
                                return Ok(());
                            }
                        }
                    }
                    let _ = init_tx.send(Ok((width, height, duration_us, fmt == DecodeFmt::Nv12, None)));
                    None
                }
            }
        } else {
            let _ = init_tx.send(Ok((width, height, duration_us, true, None)));
            None
        }
    } else {
        let _ = init_tx.send(Ok((width, height, duration_us, fmt == DecodeFmt::Nv12, None)));
        None
    };

    // `reader` is replaced on each loop iteration (reopen instead of seek at EOF).

    // ── decode loop ────────────────────────────────────────────────────────
    let mut wall_start: Option<Instant> = None;
    let mut pts_start: i64 = 0;
    let mut decode_one = false; // allow one frame decode even while paused (for seek preview)
    let mut last_speed_index = speed_index.load(Ordering::Relaxed);
    let mut was_paused = false;
    // When Some(us), decode frames without displaying/pacing until pts_us >= us.
    let mut seek_until_us: Option<u64> = None;
    let mut first_after_seek = false; // the next frame is the first since a seek request
    // Timestamp of last A/V sync correction seek; prevents rapid re-triggering.
    let mut last_av_correction: Option<Instant> = None;
    // Frame timing accumulators (verbose mode).
    let mut timing_read_ns: u64  = 0;
    let mut timing_extr_ns: u64  = 0;
    let mut timing_frames:  u64  = 0;
    let mut timing_skipped: u64  = 0; // decoded but never shown by the app
    let mut next_timing_log       = 300u64; // log after first 300 frames
    // Results of ReadSample calls made ahead of time, oldest first.
    let mut read_ahead: VecDeque<ReadResult> = VecDeque::new();
    // Consecutive ReadSample calls that returned no frame (stream tick or null sample).
    // MF uses these instead of MF_SOURCE_READERF_ENDOFSTREAM for some sources
    // (SMB network drives, some HTTP servers).  A sustained run signals EOF.
    let mut null_sample_streak: u32 = 0;
    const NULL_STREAK_EOF: u32 = 30; // 30 × 1 ms ≈ 30 ms of silence → treat as EOF

    'decode: loop {
        // ── stop signal ───────────────────────────────────────────────────
        if stop.load(Ordering::Relaxed) {
            break 'decode;
        }

        // ── seek request ───────────────────────────────────────────────────
        {
            let target = seek_request.lock().unwrap().take();
            if let Some(us) = target {
                vprintln!("Video: seek_request {:.3}s (seek_until was {:?})",
                    us as f64 / 1_000_000.0,
                    seek_until_us.map(|u| format!("{:.3}s", u as f64 / 1_000_000.0)));
                unsafe { seek_reader_to(&reader, us) };
                read_ahead.clear();
                wall_start = None;
                seek_until_us = Some(us);
                first_after_seek = true;
                decode_one = true; // show the seeked frame even if paused
                // Mute audio until the new wall clock is established at the
                // seek target frame, preventing stale/early audio from playing.
                audio_started.store(false, Ordering::Release);
            }
        }

        // ── speed change → reset pacing so we don't sleep for the accumulated deficit ──
        {
            let cur = speed_index.load(Ordering::Relaxed);
            if cur != last_speed_index {
                last_speed_index = cur;
                wall_start = None;
            }
        }

        // ── pause ──────────────────────────────────────────────────────────
        if paused.load(Ordering::Relaxed) && !decode_one {
            was_paused = true;
            thread::sleep(Duration::from_millis(5));
            continue 'decode;
        }

        // ── unpause: reset pacing ──────────────────────────────────────────
        // Without this, wall_start lags behind real time by the pause duration
        // and the video fast-forwards to catch up.
        // Audio does NOT need a seek/flush here: the audio thread sleeps during
        // pause and cpal silences without consuming the channel, so the buffer
        // is still at exactly the right position when we resume.
        if was_paused && !paused.load(Ordering::Relaxed) {
            was_paused = false;
            wall_start = None;
            audio_started.store(false, Ordering::Release);
            vprintln!("Video: unpaused — resetting wall clock pacing");
        }

        // ── take the next sample ───────────────────────────────────────────
        let t_read0 = Instant::now();
        if read_ahead.is_empty() && !read_until(&reader, FIRST_VIDEO, &mut read_ahead, 1) {
            break 'decode;
        }
        let ReadResult { flags, timestamp, sample } = read_ahead.pop_front().unwrap();
        let mut read_time = t_read0.elapsed();

        // EOF — reopen the source reader to loop cleanly.
        // Seeking after EOF is unreliable in MF (produces infinite stream ticks).
        // Check EOF *before* stream-tick: MF can return flags=0x06 (tick|EOF)
        // simultaneously; handling tick first with `continue` would skip this.
        if flags & 0x04 != 0 {
            vprintln!("Video: EOF detected, reopening reader for loop.");
            let seek_to = if loop_state.load(Ordering::Relaxed) == 2 {
                loop_start_us.load(Ordering::Relaxed)
            } else {
                0
            };
            match open_reader(url, &source, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                             FIRST_VIDEO, ALL_STREAMS, d3d.as_ref(), allow_p010) {
                Ok((new_reader, new_fmt, ..)) => {
                    reader = new_reader;
                    fmt    = new_fmt;
                    read_ahead.clear();
                    if seek_to > 0 {
                        unsafe { seek_reader_to(&reader, seek_to) };
                    }
                }
                Err(e) => {
                    eprintln!("Video: reopen failed on loop: {e}");
                    break 'decode;
                }
            }
            // Sync audio to the same loop point.
            audio_seek.store(seek_to, Ordering::Relaxed);
            audio_flush_gen.fetch_add(1, Ordering::Relaxed);
            wall_start   = None;
            seek_until_us = None;
            continue 'decode;
        }

        // No frame produced: stream tick (gap marker) or null sample.
        // MF uses these instead of MF_SOURCE_READERF_ENDOFSTREAM for some sources
        // (SMB network drives, some HTTP servers).  A sustained run means EOF.
        if flags & 0x02 != 0 || sample.is_none() {
            null_sample_streak += 1;
            if null_sample_streak >= NULL_STREAK_EOF {
                vprintln!("Video: stream-end detected via tick/null streak, reopening for loop.");
                let seek_to = if loop_state.load(Ordering::Relaxed) == 2 {
                    loop_start_us.load(Ordering::Relaxed)
                } else {
                    0
                };
                match open_reader(url, &source, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                                 FIRST_VIDEO, ALL_STREAMS, d3d.as_ref(), allow_p010) {
                    Ok((new_reader, new_fmt, ..)) => {
                        reader = new_reader;
                        fmt    = new_fmt;
                        read_ahead.clear();
                        if seek_to > 0 {
                            unsafe { seek_reader_to(&reader, seek_to) };
                        }
                    }
                    Err(e) => {
                        eprintln!("Video: reopen failed on loop: {e}");
                        break 'decode;
                    }
                }
                // Sync audio to the same loop point.
                audio_seek.store(seek_to, Ordering::Relaxed);
                audio_flush_gen.fetch_add(1, Ordering::Relaxed);
                null_sample_streak = 0;
                wall_start    = None;
                seek_until_us = None;
            } else {
                thread::sleep(Duration::from_millis(1));
            }
            continue 'decode;
        }
        null_sample_streak = 0;
        let sample = sample.unwrap();

        // ── loop-end check ─────────────────────────────────────────────────
        let pts_us = (timestamp / 10) as u64;
        if loop_state.load(Ordering::Relaxed) == 2 {
            let end = loop_end_us.load(Ordering::Relaxed);
            if pts_us >= end {
                let start = loop_start_us.load(Ordering::Relaxed);
                unsafe { seek_reader_to(&reader, start) };
                read_ahead.clear();
                // Sync audio to the loop-start point.
                audio_seek.store(start, Ordering::Relaxed);
                audio_flush_gen.fetch_add(1, Ordering::Relaxed);
                wall_start = None;
                continue 'decode;
            }
        }

        current_pts_us.store(pts_us, Ordering::Relaxed);

        // ── seek catch-up: skip pacing and display until we reach target ──
        // Keyframes can be seconds apart, so this can take a while.  Show the first
        // frame (the keyframe) meanwhile, unless the target is close.
        let is_first = std::mem::take(&mut first_after_seek);
        let is_preview = seek_until_us
            .is_some_and(|until| is_first && pts_us + SEEK_PREVIEW_MIN_US < until);
        if let Some(until) = seek_until_us.filter(|_| !is_preview) {
            if pts_us < until {
                // Still catching up — decode without displaying or sleeping.
                continue 'decode;
            }
            // Reached (or passed) the target: resume normal playback.
            seek_until_us = None;
            wall_start = None; // reset pacing so we don't try to make up lost time
            // The first displayed frame may be slightly past the requested seek
            // target due to keyframe alignment.  Sync audio to this exact PTS so
            // it starts from the same frame as video (not from the originally
            // requested position which may differ by up to one GOP).
            vprintln!("Video: seek landed at {:.3}s (target was {:.3}s) — syncing audio",
                pts_us as f64 / 1_000_000.0,
                until as f64 / 1_000_000.0);
            audio_seek.store(pts_us, Ordering::Relaxed);
            audio_flush_gen.fetch_add(1, Ordering::Relaxed);
        }

        // ── start GPU conversion ───────────────────────────────────────────
        // Done before pacing so that it, and the decode it depends on, can
        // finish while we sleep.
        let t_extr0 = Instant::now();
        let gpu_slot = match vp {
            Some(ref vp) if matches!(fmt, DecodeFmt::Nv12 | DecodeFmt::P010) => {
                let Some(slot) = vp.acquire_slot(latest, stop, &mut timing_skipped) else {
                    continue 'decode;
                };
                vp.process_frame(&slot, &sample)?;
                Some(slot)
            }
            _ => None,
        };
        let convert_time = t_extr0.elapsed();

        // ── read ahead ─────────────────────────────────────────────────────
        // After the conversion, which would otherwise queue behind these decodes.
        let t_read0 = Instant::now();
        if !is_preview && !read_until(&reader, FIRST_VIDEO, &mut read_ahead, READ_AHEAD) {
            break 'decode;
        }
        read_time += t_read0.elapsed();

        // ── speed-adjusted pacing ──────────────────────────────────────────
        let speed = SPEEDS[speed_index.load(Ordering::Relaxed) as usize];
        match wall_start {
            // Show it now.  The clock starts at the seek target.
            _ if is_preview => {}
            None => {
                // After opening or seeking, the first frame can take tens of
                // milliseconds.  Start the clock once it's ready, or the frames
                // after it are all late and some never get shown.
                if let (Some(vp), Some(_)) = (&vp, &gpu_slot) {
                    vp.wait_for_gpu()?;
                }
                wall_start = Some(Instant::now());
                pts_start = timestamp;
                // Signal the audio callback that the video clock is now
                // established — it can start playing from this moment.
                audio_started.store(true, Ordering::Release);
            }
            Some(start) => {
                let pts_elapsed_ns = (timestamp - pts_start).max(0) as u64 * 100;
                // At `speed` = 0.5 we want to take 2× wall time per PTS unit.
                let target_wall_ns = (pts_elapsed_ns as f64 / speed as f64) as u64;
                let wall_ns = start.elapsed().as_nanos() as u64;

                // A/V sync correction: when hardware decode is slower than real-time,
                // video drifts behind the wall clock indefinitely.  Once the gap
                // exceeds 3 s, seek video forward to catch up.  Only applies at 1×
                // speed (slow-motion uses the OLA, which has its own timing).
                // A 15 s cooldown prevents thrashing while the catch-up completes.
                if speed_index.load(Ordering::Relaxed) == 0 {
                    let deficit_ns = wall_ns.saturating_sub(target_wall_ns);
                    let cooldown_ok = last_av_correction
                        .map_or(true, |t| t.elapsed().as_secs() >= 15);
                    if cooldown_ok && deficit_ns > 3_000_000_000 {
                        let sync_us = pts_us + deficit_ns / 1_000;
                        eprintln!(
                            "Video: A/V sync correction — {:.1}s behind real-time, \
                             seeking to {:.3}s",
                            deficit_ns as f64 / 1_000_000_000.0,
                            sync_us as f64 / 1_000_000.0,
                        );
                        unsafe { seek_reader_to(&reader, sync_us) };
                        read_ahead.clear();
                        wall_start = None;
                        seek_until_us = Some(sync_us);
                        audio_seek.store(sync_us, Ordering::Relaxed);
                        audio_flush_gen.fetch_add(1, Ordering::Relaxed);
                        audio_started.store(false, Ordering::Release);
                        last_av_correction = Some(Instant::now());
                        continue 'decode;
                    }
                }

                if target_wall_ns > wall_ns + 1_000_000 {
                    thread::sleep(Duration::from_nanos(target_wall_ns - wall_ns - 500_000));
                }
            }
        }

        // ── frame extraction ──────────────────────────────────────────────
        // GPU path: wait for the conversion started above to finish.
        // CPU path: copy raw Y+UV planes; GPU shader handles YCbCr → RGB.
        // BGRA/YUY2: CPU converts to BGRA (only reached on HW-decode fallback).
        let t_extr0 = Instant::now();
        let frame = match fmt {
            DecodeFmt::Nv12 | DecodeFmt::P010 => {
                if let (Some(vp), Some(slot)) = (&vp, gpu_slot) {
                    vp.wait_for_gpu()?;
                    VideoFrame { data: vec![], format: VideoFormat::GpuReady(slot) }
                } else if fmt == DecodeFmt::P010 {
                    return Err(anyhow!("P010 output requires the D3D11 video processor"));
                } else {
                    match extract_nv12_raw(&sample, height as usize) {
                        Ok(f) => f,
                        Err(e) => return Err(e),
                    }
                }
            }
            DecodeFmt::Bgra => {
                match extract_bgra_via_2d(&sample, width as usize, height as usize) {
                    Ok(data) => VideoFrame { data, format: VideoFormat::Bgra },
                    Err(e) => return Err(e),
                }
            }
            DecodeFmt::Yuy2 => {
                let raw = lock_contiguous(&sample)?;
                let data = yuy2_to_bgra(&raw, width as usize, height as usize);
                VideoFrame { data, format: VideoFormat::Bgra }
            }
        };
        let t_extr1 = Instant::now();

        // Accumulate frame timing; log periodically in verbose mode.
        timing_read_ns  += read_time.as_nanos() as u64;
        timing_extr_ns  += (convert_time + t_extr1.duration_since(t_extr0)).as_nanos() as u64;
        timing_frames   += 1;
        if timing_frames >= next_timing_log {
            next_timing_log += 300;
            let avg_read = timing_read_ns / timing_frames;
            let avg_extr = timing_extr_ns / timing_frames;
            vprintln!(
                "Video timing ({timing_frames} frames): \
                 ReadSample avg={:.1}ms  extract avg={:.1}ms  total avg={:.1}ms  \
                 not shown={timing_skipped}",
                avg_read as f64 / 1_000_000.0,
                avg_extr as f64 / 1_000_000.0,
                (avg_read + avg_extr) as f64 / 1_000_000.0,
            );
        }

        if latest.lock().unwrap().replace(frame).is_some() {
            timing_skipped += 1;
        }
        // Cleared only now: a seek decodes from the keyframe before its target, so
        // it can take many frames to reach the one to show.
        if !is_preview {
            decode_one = false;
        }
    }

    Ok(())
}

fn try_set_output_format(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
    stream: u32,
    prefer_p010: bool,
) -> Result<DecodeFmt> {
    use windows::Win32::Media::MediaFoundation::*;

    // NV12 first: hardware decoders output it natively (no CPU conversion).
    // BGRA/YUY2 are fallbacks for software-only or exotic codecs.
    let candidates: &[(*const windows::core::GUID, DecodeFmt)] = &[
        (&MFVideoFormat_P010,   DecodeFmt::P010), // skipped unless prefer_p010
        (&MFVideoFormat_NV12,   DecodeFmt::Nv12),
        (&MFVideoFormat_ARGB32, DecodeFmt::Bgra),
        (&MFVideoFormat_RGB32,  DecodeFmt::Bgra),
        (&MFVideoFormat_YUY2,   DecodeFmt::Yuy2),
    ];

    for &(subtype_ptr, decode_fmt) in candidates {
        if decode_fmt == DecodeFmt::P010 && !prefer_p010 {
            continue;
        }
        let ok = unsafe {
            let out_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| anyhow!("MFCreateMediaType: {e}"))?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            out_type.SetGUID(&MF_MT_SUBTYPE, &*subtype_ptr).ok();
            reader.SetCurrentMediaType(stream, None, &out_type).is_ok()
        };
        if ok {
            return Ok(decode_fmt);
        }
    }

    Err(anyhow!("No supported output format (tried P010 if 10-bit, NV12, ARGB32, RGB32, YUY2)"))
}

// ── frame extraction helpers ──────────────────────────────────────────────

fn extract_bgra_via_2d(
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    width: usize,
    height: usize,
) -> Result<Vec<u8>> {
    use windows::Win32::Media::MediaFoundation::IMF2DBuffer;
    use windows::core::Interface as _;

    let row_bytes = width * 4;
    let mut out = vec![0u8; row_bytes * height];

    let ok = unsafe {
        let buf = sample
            .GetBufferByIndex(0)
            .map_err(|e| anyhow!("GetBufferByIndex: {e}"))?;

        if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
            let mut scan0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            buf2d.Lock2D(&mut scan0, &mut pitch)
                .map_err(|e| anyhow!("Lock2D: {e}"))?;

            for row in 0..height {
                let src = scan0.offset(row as isize * pitch as isize);
                let dst = out.as_mut_ptr().add(row * row_bytes);
                std::ptr::copy_nonoverlapping(src, dst, row_bytes);
            }

            buf2d.Unlock2D().ok();
            true
        } else {
            false
        }
    };

    if !ok {
        let raw = lock_contiguous(sample)?;
        let copy = out.len().min(raw.len());
        out[..copy].copy_from_slice(&raw[..copy]);
    }

    Ok(out)
}

/// Copy raw NV12 data from an IMF2DBuffer without any CPU colour conversion.
/// Returns a `VideoFrame` containing the Y plane (`height × stride` bytes) followed
/// immediately by the UV plane (`height/2 × stride` bytes).  The GPU shader
/// performs the YCbCr → RGB conversion.
fn extract_nv12_raw(
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    height: usize,
) -> Result<VideoFrame> {
    use windows::Win32::Media::MediaFoundation::{IMF2DBuffer, IMF2DBuffer2, MF2DBuffer_LockFlags_Read};
    use windows::core::Interface as _;

    let buf = unsafe {
        sample
            .GetBufferByIndex(0)
            .map_err(|e| anyhow!("GetBufferByIndex (NV12): {e}"))?
    };

    let mut scan0: *mut u8 = std::ptr::null_mut();
    let mut pitch: i32 = 0;

    // Prefer IMF2DBuffer2::Lock2DSize — it returns the physical buffer length,
    // which lets us derive coded_height precisely even when GetCurrentLength()
    // reports only the display-region size.  Fall back to IMF2DBuffer::Lock2D
    // + GetCurrentLength() on older runtimes where IMF2DBuffer2 is absent.
    let (physical_len, buf2d) = unsafe {
        if let Ok(b2) = buf.cast::<IMF2DBuffer2>() {
            let mut buf_start: *mut u8 = std::ptr::null_mut();
            let mut buf_size:  u32 = 0;
            if b2.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut buf_start,
                &mut buf_size,
            ).is_ok() {
                // pcbBufferLength covers the full physical NV12 allocation
                // (coded_height × stride × 3/2).  Adjust for any bytes that
                // precede scan0 so the arithmetic below stays correct.
                let pre = (scan0 as usize).saturating_sub(buf_start as usize);
                let effective = (buf_size as usize).saturating_sub(pre);
                (effective, buf.cast::<IMF2DBuffer>().ok())
            } else {
                (0usize, buf.cast::<IMF2DBuffer>().ok())
            }
        } else {
            let b = buf.cast::<IMF2DBuffer>()
                .map_err(|e| anyhow!("NV12 buffer is not IMF2DBuffer: {e}"))?;
            b.Lock2D(&mut scan0, &mut pitch)
                .map_err(|e| anyhow!("Lock2D (NV12): {e}"))?;
            let cur = buf.GetCurrentLength().unwrap_or(0) as usize;
            (cur, Some(b))
        }
    };

    let stride = pitch.unsigned_abs() as usize;

    // Determine where the UV plane really starts.
    // Hardware decoders pad coded_height to a block boundary (H.264: 16 px,
    // HEVC: 64 px), so coded_height ≥ display_height.  The UV plane starts at
    // coded_height × stride, not display_height × stride.
    //
    // Derive coded_height from the physical NV12 buffer length:
    //   total = coded_height × stride × 3/2
    //   => uv_offset = coded_height × stride = total × 2/3
    let uv_offset = if stride > 0 && physical_len >= height * stride {
        let total_rows = physical_len / stride; // coded_height × 3/2
        (total_rows / 3 * 2) * stride           // coded_height × stride
    } else {
        height * stride  // fallback: correct when coded_height == display_height
    };

    let uv_bytes = (height / 2) * stride;
    let copy_len = uv_offset + uv_bytes;
    let mut data = vec![0u8; copy_len];
    unsafe {
        std::ptr::copy_nonoverlapping(scan0, data.as_mut_ptr(), copy_len);
        if let Some(b) = buf2d { b.Unlock2D().ok(); }
    }

    Ok(VideoFrame { data, format: VideoFormat::Nv12 { stride, uv_offset } })
}

fn lock_contiguous(
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| anyhow!("ConvertToContiguousBuffer: {e}"))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: u32 = 0;
        buffer.Lock(&mut ptr, None, Some(&mut len))
            .map_err(|e| anyhow!("IMFMediaBuffer::Lock: {e}"))?;
        let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock().ok();
        Ok(bytes)
    }
}

// ── audio decode thread ───────────────────────────────────────────────────

fn audio_decode_thread(
    source: String,
    format_tx: std::sync::mpsc::Sender<Option<(u32, u16)>>,
    producer: std::sync::mpsc::SyncSender<f32>,
    paused: Arc<AtomicBool>,
    speed_index: Arc<AtomicU32>,
    audio_seek: Arc<AtomicU64>,
    audio_flush_gen: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::*;

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        const MF_VER: u32 = 0x0002_0070;
        // 0 = MFSTARTUP_FULL — needed for http(s):// URLs.
        if MFStartup(MF_VER, 0).is_err() {
            let _ = format_tx.send(None);
            CoUninitialize();
            return;
        }
        match open_and_decode_audio(
            source, &format_tx, &producer,
            &paused, &speed_index, &audio_seek, &audio_flush_gen, &stop,
        ) {
            Ok(()) => {}
            Err(e) => eprintln!("Audio decoder error: {e}"),
        }
        let _ = MFShutdown();
        CoUninitialize();
    }
}

fn open_and_decode_audio(
    source: String,
    format_tx: &std::sync::mpsc::Sender<Option<(u32, u16)>>,
    producer: &std::sync::mpsc::SyncSender<f32>,
    paused: &Arc<AtomicBool>,
    _speed_index: &Arc<AtomicU32>,
    audio_seek: &Arc<AtomicU64>,
    _audio_flush_gen: &Arc<AtomicU64>,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::core::PCWSTR;

    const FIRST_AUDIO: u32 = 0xFFFF_FFFD; // MF_SOURCE_READER_FIRST_AUDIO_STREAM
    const ALL_STREAMS: u32 = 0xFFFF_FFFE;
    const NO_SEEK: u64 = u64::MAX;

    let wide: Vec<u16> = if source.starts_with("http://") || source.starts_with("https://") {
        source.encode_utf16().chain([0u16]).collect()
    } else {
        use std::os::windows::ffi::OsStrExt;
        std::path::Path::new(&source).as_os_str().encode_wide().chain([0u16]).collect()
    };
    let url = PCWSTR(wide.as_ptr());

    let reader: IMFSourceReader = unsafe {
        MFCreateSourceReaderFromURL(url, None)
            .map_err(|e| anyhow!("Audio: open failed: {e}"))?
    };

    unsafe {
        reader.SetStreamSelection(ALL_STREAMS, false).ok();
        if reader.SetStreamSelection(FIRST_AUDIO, true).is_err() {
            eprintln!("Audio: no audio stream found in {source}");
            let _ = format_tx.send(None);
            return Ok(());
        }
    }

    // Read the codec's native format before requesting PCM conversion.
    // We need native_sr to detect HE-AAC SBR (output_sr = 2 × native_sr).
    let native_sr: u32 = unsafe {
        reader.GetNativeMediaType(FIRST_AUDIO, 0).ok().map_or(0, |native| {
            let sr    = native.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
            let ch    = native.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0);
            let bits  = native.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
            let sub   = native.GetGUID(&MF_MT_SUBTYPE).ok();
            vprintln!("Audio native: {sr} Hz  {ch} ch  {bits}-bit  subtype={sub:?}");
            sr
        })
    };

    // Request 32-bit float PCM output.
    let format_ok = unsafe {
        let out_type = MFCreateMediaType()
            .map_err(|e| anyhow!("MFCreateMediaType: {e}"))?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ok();
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float).ok();
        out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32).ok();
        let r = reader.SetCurrentMediaType(FIRST_AUDIO, None, &out_type);
        if r.is_err() { eprintln!("Audio: SetCurrentMediaType(Float) failed: {r:?}"); }
        r.is_ok()
    };

    if !format_ok {
        let _ = format_tx.send(None);
        return Ok(());
    }

    let (sample_rate, channels) = unsafe {
        let cur = reader
            .GetCurrentMediaType(FIRST_AUDIO)
            .map_err(|e| anyhow!("GetCurrentMediaType (audio): {e}"))?;
        let sr          = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(48_000);
        let ch          = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2) as u16;
        let bits        = cur.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
        let block_align = cur.GetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT).unwrap_or(0);
        let avg_bps     = cur.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND).unwrap_or(0);
        vprintln!(
            "Audio: {sr} Hz  {ch} ch  {bits}-bit  block_align={block_align} B/frame  avg={avg_bps} B/s"
        );
        // For float32 PCM: expected block alignment = channels × 4 bytes.
        let expected_block = ch as u32 * 4;
        if bits != 32 {
            eprintln!("Audio WARNING: expected 32-bit float but MF reports {bits}-bit — samples will be misinterpreted");
        }
        if block_align != expected_block {
            eprintln!(
                "Audio WARNING: block_align={block_align} but expected {expected_block} \
                 ({ch} ch × 4 bytes) — byte count per frame is wrong"
            );
        }
        (sr, ch)
    };

    // HE-AAC with Spectral Band Replication (SBR) reports output_sr = 2 × native_sr.
    // MF's decoder delivers frames at the *native* rate (e.g. 1024 frames per AAC
    // frame at 24 kHz) rather than the expected upsampled count (2048 at 48 kHz).
    // Playing those frames at the reported 48 kHz produces exactly 2× speed / one
    // octave of pitch shift.  Fix: use native_sr so the cpal resampler compensates.
    let effective_sr = if native_sr > 0 && sample_rate == 2 * native_sr {
        vprintln!(
            "Audio: HE-AAC SBR detected (native {native_sr} Hz → reported {sample_rate} Hz) \
             — using {native_sr} Hz for playback"
        );
        native_sr
    } else {
        sample_rate
    };
    let _ = format_tx.send(Some((effective_sr, channels)));

    let mut first_sample_logged  = false;
    let mut total_frames_sent: u64 = 0;
    let mut next_timing_check: u64 = 5 * effective_sr as u64;
    let mut seek_ts_us: u64 = 0; // PTS at the time of last seek/reset, for relative ratio
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // Don't advance the audio stream while paused.  Without this the
        // decode thread races through the file and the audio channel fills
        // with audio that is seconds ahead of the current video position.
        if paused.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        // Handle seek request from the main thread.
        let seek_us = audio_seek.load(Ordering::Relaxed);
        if seek_us != NO_SEEK
            && audio_seek
                .compare_exchange(seek_us, NO_SEEK, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            vprintln!("Audio: seeking to {:.3}s", seek_us as f64 / 1_000_000.0);
            unsafe { seek_reader_to(&reader, seek_us) };
            // flush_gen was already bumped by the video thread; the cpal callback will
            // drain stale samples and reset the A/V sync counters.
            total_frames_sent = 0;
            next_timing_check = 5 * effective_sr as u64;
            seek_ts_us = seek_us;
            first_sample_logged = false;
        }

        // Throttle: if the channel is full, wait for the consumer to catch up.
        // (sync_channel capacity is the full ~2 s ring; full means we're well ahead.)
        // We detect fullness by a failed try_send below; no pre-check needed here.

        // Read next audio sample from MF.
        let mut flags: u32 = 0;
        let mut timestamp: i64 = 0;
        let mut sample: Option<IMFSample> = None;
        let read_ok = unsafe {
            reader
                .ReadSample(
                    FIRST_AUDIO,
                    0,
                    None,
                    Some(&mut flags as *mut u32 as *mut _),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
                .is_ok()
        };
        if !read_ok || flags & 0x01 != 0 {
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        if flags & 0x04 != 0 {
            // EOF — seek back to the start and keep filling.  The video decode
            // thread owns loop synchronisation: it will set audio_seek and bump
            // audio_flush_gen when it loops, so the cpal callback flushes stale
            // audio at the correct moment.  Don't flush here — that would drain
            // samples the cpal thread hasn't played yet.
            unsafe { seek_reader_to(&reader, 0) };
            continue;
        }

        let Some(sample) = sample else { continue };

        let bytes = lock_contiguous(&sample)?;

        // On the first sample: log how many bytes MF delivered and whether
        // they look like a valid float32 buffer.  This catches format
        // mismatches (e.g. MF delivering 16-bit PCM would produce a byte
        // count that is not divisible by channels×4).
        if !first_sample_logged {
            first_sample_logged = true;
            let frame_bytes = channels as usize * 4; // float32 interleaved
            let frames = bytes.len() / frame_bytes;
            let remainder = bytes.len() % frame_bytes;
            vprintln!(
                "Audio: first MF sample = {} bytes → {} frames ({} ch × 4 B) \
                 remainder={remainder}{}",
                bytes.len(), frames, channels,
                if remainder != 0 { " ← MISMATCH" } else { "" },
            );
            let ts_us = (timestamp / 10) as u64;
            vprintln!("Audio: first sample timestamp = {:.3}s", ts_us as f64 / 1_000_000.0);
        }

        // Interpret raw bytes as little-endian f32 PCM.
        let floats: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();

        // Check how many frames we've pushed vs how far the PTS has advanced.
        // If ratio >> 1.0, MF is delivering more samples than the timestamp
        // implies — a codec/container rate mismatch — and audio will play fast.
        let frames_here = floats.len() / channels as usize;
        total_frames_sent += frames_here as u64;
        if total_frames_sent >= next_timing_check {
            next_timing_check += 5 * effective_sr as u64;
            let ts_us = (timestamp / 10) as u64;
            let elapsed_us = ts_us.saturating_sub(seek_ts_us);
            if elapsed_us > 0 {
                let expected = elapsed_us * effective_sr as u64 / 1_000_000;
                let ratio    = total_frames_sent as f64 / expected as f64;
                vprintln!(
                    "Audio timing: {total_frames_sent} frames sent  ts={:.1}s (+{:.1}s from seek)  ratio={ratio:.3}{}",
                    ts_us as f64 / 1_000_000.0,
                    elapsed_us as f64 / 1_000_000.0,
                    if (ratio - 1.0).abs() > 0.1 { "  ← MISMATCH" } else { "" },
                );
            }
        }
        // Warn if MF changes the frame size after a seek (SBR may toggle on/off).
        if first_sample_logged {
            let expected_frame_bytes = channels as usize * 4;
            let expected_1x = 1024 * expected_frame_bytes; // native AAC frame
            let expected_2x = 2048 * expected_frame_bytes; // SBR-upsampled
            if bytes.len() != expected_1x && bytes.len() != expected_2x {
                eprintln!("Audio WARNING: unexpected frame size {} bytes ({} frames)",
                    bytes.len(), bytes.len() / expected_frame_bytes);
            }
        }

        // Push all floats into the channel, yielding when it is full.
        for &sample in floats.iter() {
            // Abort if a seek or stop arrives — don't fill the channel with stale audio.
            if audio_seek.load(Ordering::Relaxed) != NO_SEEK
                || stop.load(Ordering::Relaxed)
            {
                break;
            }
            // Block-send: parks this thread until there is room.
            // The channel is disconnected only when VideoDecoder is dropped.
            if producer.send(sample).is_err() {
                return Ok(()); // consumer gone, shut down
            }
        }
    }

    Ok(())
}

fn yuy2_to_bgra(src: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut dst = vec![0u8; w * h * 4];

    for row in 0..h {
        for col in 0..w {
            let base = row * w * 2 + (col & !1) * 2;
            let y    = src[base + if col & 1 == 0 { 0 } else { 2 }] as i32 - 16;
            let u    = src[base + 1] as i32 - 128;
            let v    = src[base + 3] as i32 - 128;

            let c = 298 * y;
            let r = ((c           + 409 * v + 128) >> 8).clamp(0, 255) as u8;
            let g = ((c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
            let b = ((c + 516 * u           + 128) >> 8).clamp(0, 255) as u8;

            let i = (row * w + col) * 4;
            dst[i]     = b;
            dst[i + 1] = g;
            dst[i + 2] = r;
            dst[i + 3] = 255;
        }
    }
    dst
}
