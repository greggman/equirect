//! Generates sample videos for testing equirect.
//!
//!     cargo run --release --example make-test-videos -- --help
//!
//! Every frame is ray traced here and piped to ffmpeg as raw 10-bit YUV, so each
//! projection is rendered directly rather than warped from another video.
//!
//! The scene is a 6 x 4 x 6 m room with a 0.5 m grid and a name on every wall, with
//! the camera in the middle and a spinning cube 1.6 m in front of it. The front wall has
//! * a frame counter, to spot dropped or repeated frames
//! * a bar sweeping at constant speed, to spot judder
//! * a dot that flashes with a beep every second, to check audio sync
//! * L / R in the left / right eye's image, to spot swapped eyes

use std::collections::HashSet;
use std::f32::consts::PI;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Mutex, mpsc};

// ── what to make ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Proj { Flat, Equirect180, Equirect360, Fisheye180, DualFisheye360 }

#[derive(Clone, Copy, PartialEq)]
enum Stereo { Mono, Lr, Rl, Tb, Bt }

#[derive(Clone, Copy, PartialEq)]
enum Pattern {
    Room(Proj, Stereo),
    /// Alternates full black and full white frames: any tear is a visible edge.
    Flash,
    /// White bar moving sideways fast: tears show up as a break in the bar.
    MovingBar,
    /// Colour bars above grey, dark grey and colour ramps.
    ColorBars,
}

#[derive(Clone, Copy, PartialEq)]
enum Codec { H264, Hevc8, Hevc10, Vp9, Vp9_10, Av1, Av1_10 }

#[derive(Clone, Copy, PartialEq)]
enum Audio { Stereo, None, Mono44k, Surround51 }

struct Clip {
    /// Path below the output folder. The extension picks the container.
    path: String,
    size: (usize, usize),
    /// Frames per second as a fraction.
    fps: (u32, u32),
    pattern: Pattern,
    codec: Codec,
    audio: Audio,
    /// Extra ffmpeg output arguments.
    extra: &'static [&'static str],
    /// Copy the video stream of this other clip instead of rendering and encoding.
    copy_of: Option<String>,
}

fn clips() -> Vec<Clip> {
    use Codec::*;
    use Pattern::*;
    use Proj::*;
    use Stereo::*;

    const FPS60: (u32, u32) = (60, 1);
    const SBS180: Pattern = Room(Equirect180, Lr);
    let clip = |path: &str, size, fps, pattern, codec| Clip {
        path: path.into(), size, fps, pattern, codec,
        audio: Audio::Stereo, extra: &[], copy_of: None,
    };
    let mut v: Vec<Clip> = Vec::new();

    // Every video mode, projection and stereo layout the settings panel offers.
    for (name, size, proj, stereo) in [
        ("2d",                  (1920, 1080), Flat,           Mono),
        ("3d-lr",               (3840, 1080), Flat,           Lr),
        ("3d-tb",               (1920, 2160), Flat,           Tb),
        ("180-mono",            (2048, 2048), Equirect180,    Mono),
        ("180-lr",              (4096, 2048), Equirect180,    Lr),
        ("180-rl",              (4096, 2048), Equirect180,    Rl),
        ("180-tb",              (2048, 4096), Equirect180,    Tb),
        ("180-bt",              (2048, 4096), Equirect180,    Bt),
        ("360-mono",            (4096, 2048), Equirect360,    Mono),
        ("360-lr",              (7680, 1920), Equirect360,    Lr),
        ("360-tb",              (4096, 4096), Equirect360,    Tb),
        ("180-fisheye-mono",    (2048, 2048), Fisheye180,     Mono),
        ("180-fisheye-lr",      (4096, 2048), Fisheye180,     Lr),
        ("360-dualfisheye-mono",(4096, 2048), DualFisheye360, Mono),
    ] {
        v.push(clip(&format!("layouts/{name}.mp4"), size, FPS60, Room(proj, stereo), Hevc8));
    }

    for (name, size) in [
        ("2048x1024", (2048, 1024)), ("3840x1920", (3840, 1920)), ("5760x2880", (5760, 2880)),
        ("7680x3840", (7680, 3840)), ("8192x4096", (8192, 4096)),
    ] {
        v.push(clip(&format!("sizes/180-lr-{name}-hevc10.mp4"), size, FPS60, SBS180, Hevc10));
    }
    // The largest frame common hardware decoders accept.
    v.push(clip("sizes/360-tb-8192x8192-30fps-hevc10.mp4", (8192, 8192), (30, 1), Room(Equirect360, Tb), Hevc10));
    // Not a multiple of 16, so the decoded surface is larger than the picture.
    v.push(clip("sizes/2d-1366x770-h264.mp4", (1366, 770), FPS60, Room(Flat, Mono), H264));
    // ~100 Mbit/s of incompressible noise.
    v.push(Clip {
        extra: &["-vf", "noise=alls=12:allf=t", "-b:v", "100M", "-maxrate", "120M", "-bufsize", "100M"],
        ..clip("sizes/180-lr-8192x4096-hevc10-100mbps.mp4", (8192, 4096), FPS60, SBS180, Hevc10)
    });

    for (name, fps) in [
        ("23.976", (24000, 1001)), ("25", (25, 1)), ("30", (30, 1)), ("59.94", (60000, 1001)),
        ("90", (90, 1)), ("120", (120, 1)),
    ] {
        v.push(clip(&format!("framerates/180-lr-4k-{name}fps.mp4"), (4096, 2048), fps, SBS180, Hevc10));
    }

    v.push(clip("tearing/flash-8k-hevc10.mp4",      (8192, 4096), FPS60, Flash,     Hevc10));
    v.push(clip("tearing/flash-4k-h264.mp4",        (3840, 2160), FPS60, Flash,     H264));
    v.push(clip("tearing/moving-bar-8k-hevc10.mp4", (8192, 4096), FPS60, MovingBar, Hevc10));

    for (name, codec) in [
        ("h264", H264), ("hevc8", Hevc8), ("hevc10", Hevc10), ("vp9-10", Vp9_10), ("av1-10", Av1_10),
    ] {
        v.push(clip(&format!("color/bars-{name}.mp4"), (1920, 1080), (30, 1), ColorBars, codec));
    }
    v.push(Clip {
        extra: &["-vf", "scale=out_range=pc", "-color_range", "pc"],
        ..clip("color/bars-h264-fullrange.mp4", (1920, 1080), (30, 1), ColorBars, H264)
    });

    for (name, audio) in [
        ("none", Audio::None), ("mono-44.1k", Audio::Mono44k), ("5.1", Audio::Surround51),
    ] {
        v.push(Clip {
            audio,
            ..clip(&format!("audio/2d-{name}.mp4"), (1920, 1080), FPS60, Room(Flat, Mono), H264)
        });
    }

    // Codec x container. H.264 stops at 4K because hardware decoders do.
    for (codec, name, size, containers) in [
        (H264,   "4k-h264",   (4096, 2048), &["mp4", "m4v", "mkv"][..]),
        (Hevc8,  "8k-hevc8",  (8192, 4096), &["mp4", "mkv"]),
        (Hevc10, "8k-hevc10", (8192, 4096), &["mp4", "mkv"]),
        (Vp9,    "8k-vp9",    (8192, 4096), &["webm", "mkv", "mp4"]),
        (Vp9_10, "8k-vp9-10", (8192, 4096), &["webm", "mkv", "mp4"]),
        (Av1,    "4k-av1",    (4096, 2048), &["mp4", "mkv", "webm"]),
        (Av1_10, "4k-av1-10", (4096, 2048), &["mp4", "mkv", "webm"]),
        (Av1_10, "8k-av1-10", (8192, 4096), &["mp4", "mkv", "webm"]),
    ] {
        let path = |c: &str| format!("codecs/180-lr-{name}.{c}");
        for (i, c) in containers.iter().enumerate() {
            v.push(Clip {
                copy_of: (i > 0).then(|| path(containers[0])),
                ..clip(&path(c), size, FPS60, SBS180, codec)
            });
        }
    }
    v
}

// ── vectors ───────────────────────────────────────────────────────────────────

type V3 = [f32; 3];
fn add(a: V3, b: V3) -> V3 { [a[0] + b[0], a[1] + b[1], a[2] + b[2]] }
fn sub(a: V3, b: V3) -> V3 { [a[0] - b[0], a[1] - b[1], a[2] - b[2]] }
fn mul(a: V3, s: f32) -> V3 { [a[0] * s, a[1] * s, a[2] * s] }
fn dot(a: V3, b: V3) -> f32 { a[0] * b[0] + a[1] * b[1] + a[2] * b[2] }
fn mix(a: V3, b: V3, t: f32) -> V3 { add(mul(a, 1.0 - t), mul(b, t)) }

// ── text ──────────────────────────────────────────────────────────────────────

/// 5x7 glyphs, one byte per row, bit 4 = leftmost pixel.
fn glyph(c: char) -> [u8; 7] {
    match c {
        '0' => [14, 17, 19, 21, 25, 17, 14], '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],     '3' => [31, 2, 4, 2, 1, 17, 14],
        '4' => [2, 6, 10, 18, 31, 2, 2],     '5' => [31, 16, 30, 1, 1, 17, 14],
        '6' => [6, 8, 16, 30, 17, 17, 14],   '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14], '9' => [14, 17, 17, 15, 1, 2, 12],
        'A' => [14, 17, 17, 31, 17, 17, 17], 'B' => [30, 17, 17, 30, 17, 17, 30],
        'C' => [14, 17, 16, 16, 16, 17, 14], 'E' => [31, 16, 16, 30, 16, 16, 31],
        'F' => [31, 16, 16, 30, 16, 16, 16], 'G' => [14, 17, 16, 23, 17, 17, 15],
        'H' => [17, 17, 17, 31, 17, 17, 17], 'I' => [14, 4, 4, 4, 4, 4, 14],
        'K' => [17, 18, 20, 24, 20, 18, 17], 'L' => [16, 16, 16, 16, 16, 16, 31],
        'N' => [17, 17, 25, 21, 19, 17, 17], 'O' => [14, 17, 17, 17, 17, 17, 14],
        'R' => [30, 17, 17, 30, 20, 18, 17], 'T' => [31, 4, 4, 4, 4, 4, 4],
        _ => [0; 7],
    }
}

/// Is (u, v) inside `text` of height `h` centred on (cu, cv)?
fn in_text(text: &str, u: f32, v: f32, cu: f32, cv: f32, h: f32) -> bool {
    let px = h / 7.0;
    let row = ((cv + h * 0.5 - v) / px).floor();
    if !(0.0..7.0).contains(&row) { return false; }
    let width = (text.len() * 6 - 1) as f32 * px;
    let col = ((u - cu + width * 0.5) / px).floor();
    if col < 0.0 || col >= (text.len() * 6) as f32 { return false; }
    let (i, x) = (col as usize / 6, col as usize % 6);
    x < 5 && glyph(text.as_bytes()[i] as char)[row as usize] >> (4 - x) & 1 == 1
}

// ── room ──────────────────────────────────────────────────────────────────────

const ROOM: V3 = [3.0, 2.0, 3.0]; // half size
const CUBE_POS: V3 = [0.0, -0.05, -1.6];
const CUBE_HALF: f32 = 0.25;
const HALF_IPD: f32 = 0.032;
/// How long the beep and the flashing dot last each second.
const BEEP_SECS: f32 = 0.05;

/// What changes from frame to frame.
struct Moment {
    counter: String,
    beep: bool,
    bar_x: f32,
    /// Rows are the cube's axes in world space.
    cube: [V3; 3],
}

impl Moment {
    fn new(frame: usize, fps: (u32, u32)) -> Self {
        let t = (frame as f64 * fps.1 as f64 / fps.0 as f64) as f32;
        let (sy, cy) = (t * PI * 0.5).sin_cos();
        let (sx, cx) = (t * PI * 0.25).sin_cos();
        Self {
            counter: format!("{frame:05}"),
            beep: (t + 1e-4).fract() < BEEP_SECS,
            // Back and forth, one crossing every 2 s.
            bar_x: 2.4 * (1.0 - 2.0 * ((t * 0.5).rem_euclid(2.0) - 1.0).abs()),
            cube: [[cy, 0.0, -sy], [sy * sx, cx, cy * sx], [sy * cx, -sx, cy * cx]],
        }
    }
}

/// Antialiased coverage of a line of half width `hw` at distance `d`.
fn line(d: f32, hw: f32, footprint: f32) -> f32 {
    ((hw - d.abs()) / footprint + 0.5).clamp(0.0, 1.0) * (2.0 * hw / footprint).min(1.0)
}
fn grid(x: f32, step: f32, hw: f32, footprint: f32) -> f32 {
    line(x - (x / step).round() * step, hw, footprint)
}

/// `pixel` is the angle one pixel covers, used for antialiasing.
fn trace(o: V3, d: V3, pixel: f32, eye: &str, m: &Moment) -> V3 {
    cube(o, d, pixel, m).unwrap_or_else(|| wall(o, d, pixel, eye, m))
}

fn cube(o: V3, d: V3, pixel: f32, m: &Moment) -> Option<V3> {
    let to = sub(CUBE_POS, o);
    let along = dot(to, d);
    if along < 0.0 || dot(to, to) - along * along > 3.0 * CUBE_HALF * CUBE_HALF { return None; }
    let ro = [-dot(m.cube[0], to), -dot(m.cube[1], to), -dot(m.cube[2], to)];
    let rd = [dot(m.cube[0], d), dot(m.cube[1], d), dot(m.cube[2], d)];
    let (mut near, mut far, mut axis) = (f32::MIN, f32::MAX, 0);
    for i in 0..3 {
        let a = (-CUBE_HALF - ro[i]) / rd[i];
        let b = (CUBE_HALF - ro[i]) / rd[i];
        if a.min(b) > near { near = a.min(b); axis = i; }
        far = far.min(a.max(b));
    }
    if near > far { return None; }
    const FACES: [V3; 6] = [
        [0.90, 0.25, 0.20], [0.20, 0.75, 0.85], [0.95, 0.80, 0.20],
        [0.55, 0.35, 0.85], [0.30, 0.80, 0.35], [0.95, 0.55, 0.15],
    ];
    let side = (rd[axis] > 0.0) as usize;
    let p = add(ro, mul(rd, near));
    let (u, v) = (p[(axis + 1) % 3], p[(axis + 2) % 3]);
    let fp = pixel * near / rd[axis].abs().max(0.05);
    let n = mul(m.cube[axis], -rd[axis].signum());
    let light = 0.65 + 0.35 * dot(n, [0.36, 0.80, 0.48]);
    let edge = line(CUBE_HALF - u.abs().max(v.abs()), 0.012, fp).max(grid(u, 0.125, 0.002, fp)).max(grid(v, 0.125, 0.002, fp));
    Some(mix(mul(FACES[axis * 2 + side], light), [0.03; 3], edge))
}

fn wall(o: V3, d: V3, pixel: f32, eye: &str, m: &Moment) -> V3 {
    let (mut t, mut axis) = (f32::MAX, 0);
    for i in 0..3 {
        let ti = (ROOM[i] * d[i].signum() - o[i]) / d[i];
        if ti < t { t = ti; axis = i; }
    }
    let p = add(o, mul(d, t));
    // u runs right and v up as seen from inside.
    let (u, v, name, color): (f32, f32, &str, V3) = match (axis, d[axis] > 0.0) {
        (2, false) => ( p[0], p[1], "FRONT",   [0.16, 0.27, 0.50]),
        (2, true)  => (-p[0], p[1], "BACK",    [0.52, 0.33, 0.12]),
        (0, false) => (-p[2], p[1], "LEFT",    [0.50, 0.15, 0.17]),
        (0, true)  => ( p[2], p[1], "RIGHT",   [0.13, 0.42, 0.20]),
        (1, true)  => ( p[0], p[2], "CEILING", [0.48, 0.48, 0.52]),
        _          => ( p[0], -p[2], "FLOOR",  [0.22, 0.20, 0.24]),
    };
    let fp = pixel * t / d[axis].abs().max(0.05);
    let thin = grid(u, 0.5, 0.006, fp).max(grid(v, 0.5, 0.006, fp));
    let thick = grid(u, 1.0, 0.014, fp).max(grid(v, 1.0, 0.014, fp));
    let c = mix(color, [0.80; 3], (thin * 0.55).max(thick));

    const WHITE: V3 = [1.0; 3];
    const YELLOW: V3 = [1.0, 0.9, 0.2];
    if name != "FRONT" {
        return if in_text(name, u, v, 0.0, 0.25, 0.45) { WHITE } else { c };
    }
    if in_text(name, u, v, 0.0, 1.35, 0.3) { return WHITE; }
    if in_text(&m.counter, u, v, 0.0, 1.0, 0.22) { return YELLOW; }
    if in_text(eye, u, v, -1.75, 0.25, 0.4) { return YELLOW; }
    let dot_r = ((u - 1.75).powi(2) + (v - 0.25).powi(2)).sqrt();
    if dot_r < 0.25 { return if m.beep { WHITE } else { [0.05; 3] }; }
    if (v + 1.25).abs() < 0.2 { return mix(mul(c, 0.4), WHITE, line(u - m.bar_x, 0.04, fp)); }
    c
}

/// Ray for a position in one eye's image (0..1, top left origin), or `None` outside
/// the fisheye circle. The inverse of src/shaders/video-quad.wgsl. `side` is -1 for
/// the left eye, 1 for the right and 0 for mono.
fn ray(proj: Proj, u: f32, v: f32, aspect: f32, side: f32) -> Option<(V3, V3)> {
    let e = side * HALF_IPD;
    let fisheye = |x: f32, y: f32| {
        let r = (x * x + y * y).sqrt();
        let (s, c) = (r * PI * 0.5).sin_cos();
        let k = if r > 1e-6 { s / r } else { PI * 0.5 };
        (r <= 1.0).then_some([x * k, y * k, -c])
    };
    let equirect = |fov: f32| {
        let (slon, clon) = ((u - 0.5) * fov).sin_cos();
        let (slat, clat) = ((0.5 - v) * PI).sin_cos();
        ([slon * clat, slat, -clon * clat], slon, clon)
    };
    Some(match proj {
        Proj::Flat => {
            // 90 degrees wide. The front wall sits at screen depth.
            let z = ROOM[2];
            let d = [(2.0 * u - 1.0) * z - e, (1.0 - 2.0 * v) * z / aspect, -z];
            ([e, 0.0, 0.0], mul(d, 1.0 / dot(d, d).sqrt()))
        }
        Proj::Equirect180 => ([e, 0.0, 0.0], equirect(PI).0),
        Proj::Equirect360 => {
            // Eyes turn with the view direction, so depth works all the way round.
            let (d, slon, clon) = equirect(2.0 * PI);
            ([e * clon, 0.0, e * slon], d)
        }
        Proj::Fisheye180 => ([e, 0.0, 0.0], fisheye(2.0 * u - 1.0, 1.0 - 2.0 * v)?),
        Proj::DualFisheye360 => {
            let back = u >= 0.5;
            let d = fisheye(4.0 * u - if back { 3.0 } else { 1.0 }, 1.0 - 2.0 * v)?;
            ([0.0; 3], if back { [-d[0], d[1], -d[2]] } else { d })
        }
    })
}

fn room_pixel(proj: Proj, stereo: Stereo, x: usize, y: usize, (w, h): (usize, usize), m: &Moment) -> V3 {
    let (ew, eh) = match stereo {
        Stereo::Mono => (w, h),
        Stereo::Lr | Stereo::Rl => (w / 2, h),
        Stereo::Tb | Stereo::Bt => (w, h / 2),
    };
    let second = x >= ew || y >= eh;
    let (side, eye) = match stereo {
        Stereo::Mono => (0.0, ""),
        Stereo::Lr | Stereo::Tb if !second => (-1.0, "L"),
        Stereo::Rl | Stereo::Bt if second => (-1.0, "L"),
        _ => (1.0, "R"),
    };
    let u = ((x % ew) as f32 + 0.5) / ew as f32;
    let v = ((y % eh) as f32 + 0.5) / eh as f32;
    let fov = match proj {
        Proj::Flat => PI * 0.5,
        Proj::Equirect180 | Proj::Fisheye180 => PI,
        Proj::Equirect360 | Proj::DualFisheye360 => 2.0 * PI,
    };
    match ray(proj, u, v, ew as f32 / eh as f32, side) {
        Some((o, d)) => trace(o, d, fov / ew as f32, eye, m),
        None => [0.0; 3],
    }
}

// ── other patterns ────────────────────────────────────────────────────────────

fn color_bars(x: usize, y: usize, (w, h): (usize, usize)) -> V3 {
    let u = x as f32 / (w - 1) as f32;
    match y * 6 / h {
        0..3 => {
            // white yellow cyan green magenta red blue black
            let i = 7 - x * 8 / w;
            [(i >> 1 & 1) as f32, (i >> 2 & 1) as f32, (i & 1) as f32]
        }
        3 => [u; 3],
        4 => [u * 0.15; 3], // banding shows here when 10 bits are cut to 8
        _ => [u, 0.0, 1.0 - u],
    }
}

fn pixel(pattern: Pattern, x: usize, y: usize, size: (usize, usize), frame: usize, m: &Moment) -> V3 {
    match pattern {
        Pattern::Room(proj, stereo) => room_pixel(proj, stereo, x, y, size, m),
        Pattern::Flash => [(frame % 2) as f32; 3],
        Pattern::MovingBar => {
            // Crosses the picture in 64 frames.
            let left = frame * size.0 / 64 % size.0;
            [if (x + size.0 - left) % size.0 < size.0 / 16 { 1.0 } else { 0.1 }; 3]
        }
        Pattern::ColorBars => color_bars(x, y, size),
    }
}

// ── rendering ─────────────────────────────────────────────────────────────────

/// Renders one frame as yuv420p10le, BT.709 limited range.
fn render(clip: &Clip, frame: usize, out: &mut Vec<u16>) {
    let (w, h) = clip.size;
    out.resize(w * h * 3 / 2, 0);
    let moment = Moment::new(frame, clip.fps);
    let (luma, chroma) = out.split_at_mut(w * h);
    let (cb, cr) = chroma.split_at_mut(w * h / 4);

    const ROWS: usize = 8; // chroma rows per job
    let jobs = Mutex::new(
        luma.chunks_mut(w * 2 * ROWS)
            .zip(cb.chunks_mut(w / 2 * ROWS).zip(cr.chunks_mut(w / 2 * ROWS)))
            .enumerate(),
    );
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let Some((job, (luma, (cb, cr)))) = jobs.lock().unwrap().next() else { break };
                for i in 0..cb.len() {
                    let (cx, cy) = (i % (w / 2), i / (w / 2));
                    let mut sum = [0.0; 3];
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let (x, y) = (cx * 2 + dx, cy * 2 + dy);
                        let c = pixel(clip.pattern, x, y + job * ROWS * 2, clip.size, frame, &moment);
                        luma[y * w + x] = (64.0 + 876.0 * dot(c, LUMA) + 0.5) as u16;
                        sum = add(sum, c);
                    }
                    let c = mul(sum, 0.25);
                    let y = dot(c, LUMA);
                    cb[i] = (512.0 + 896.0 * (c[2] - y) / 1.8556 + 0.5) as u16;
                    cr[i] = (512.0 + 896.0 * (c[0] - y) / 1.5748 + 0.5) as u16;
                }
            });
        }
    });
}
const LUMA: V3 = [0.2126, 0.7152, 0.0722];

// ── ffmpeg ────────────────────────────────────────────────────────────────────

fn video_args(codec: Codec) -> &'static [&'static str] {
    match codec {
        Codec::H264 => &["-c:v", "libx264", "-preset", "fast", "-crf", "18", "-pix_fmt", "yuv420p"],
        Codec::Hevc8 => &["-c:v", "libx265", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p",
            "-tag:v", "hvc1", "-x265-params", "log-level=error"],
        Codec::Hevc10 => &["-c:v", "libx265", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p10le",
            "-tag:v", "hvc1", "-x265-params", "log-level=error"],
        Codec::Vp9 => &["-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "7", "-row-mt", "1",
            "-tile-columns", "4", "-crf", "30", "-b:v", "0", "-pix_fmt", "yuv420p"],
        Codec::Vp9_10 => &["-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "7", "-row-mt", "1",
            "-tile-columns", "4", "-crf", "30", "-b:v", "0", "-pix_fmt", "yuv420p10le", "-profile:v", "2"],
        Codec::Av1 => &["-c:v", "libsvtav1", "-preset", "8", "-crf", "30", "-pix_fmt", "yuv420p"],
        Codec::Av1_10 => &["-c:v", "libsvtav1", "-preset", "8", "-crf", "30", "-pix_fmt", "yuv420p10le"],
    }
}

/// Starts ffmpeg for `clip`, writing to `out`.
fn ffmpeg(exe: &Path, clip: &Clip, copy_from: Option<&Path>, secs: f64, out: &Path) -> Command {
    let mut c = Command::new(exe);
    c.env("SVT_LOG", "1"); // errors only
    c.args(["-hide_banner", "-loglevel", "error", "-nostats", "-y"]);
    if let Some(src) = copy_from {
        c.arg("-i").arg(src);
    } else {
        c.args(["-f", "rawvideo", "-pix_fmt", "yuv420p10le"]);
        c.args(["-s", &format!("{}x{}", clip.size.0, clip.size.1)]);
        c.args(["-r", &format!("{}/{}", clip.fps.0, clip.fps.1)]);
        c.args(["-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"]);
        c.args(["-i", "-"]);
    }
    let ext = Path::new(&clip.path).extension().and_then(|e| e.to_str()).unwrap_or("");
    if clip.audio != Audio::None {
        // Each channel beeps at its own pitch.
        let (channels, layout, rate) = match clip.audio {
            Audio::Mono44k => (1, "mono", 44100),
            Audio::Surround51 => (6, "5.1", 48000),
            _ => (2, "stereo", 48000),
        };
        let beeps: Vec<String> = (0..channels)
            .map(|i| format!("0.3*sin({}*PI*t)*lt(mod(t,1),{BEEP_SECS})", 1320 + i * 220))
            .collect();
        c.args(["-f", "lavfi", "-i", &format!("aevalsrc=exprs={}:c={layout}:s={rate}:d={secs}",
            beeps.join("|").replace(',', "\\,"))]);
        let free_codec = matches!(clip.codec, Codec::Vp9 | Codec::Vp9_10 | Codec::Av1 | Codec::Av1_10);
        let opus = ext == "webm" || (ext == "mkv" && free_codec);
        c.args(["-map", "0:v", "-map", "1:a", "-b:a", "192k", "-c:a", if opus { "libopus" } else { "aac" }]);
    }
    if copy_from.is_some() {
        c.args(["-c:v", "copy"]);
    } else {
        c.args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"]);
        // Keyframe every second, so seeking is quick.
        c.args(["-g", &clip.fps.0.div_ceil(clip.fps.1).to_string()]);
        c.args(video_args(clip.codec)).args(clip.extra);
    }
    c.args(match ext {
        "webm" => &["-f", "webm"][..],
        "mkv" => &["-f", "matroska"],
        _ => &["-f", "mp4", "-movflags", "+faststart"],
    });
    c.arg(out);
    c
}

fn make(exe: &Path, clip: &Clip, root: &Path, secs: f64) -> Result<(), String> {
    let out = root.join(&clip.path);
    // Written under another name first, so an interrupted run leaves no broken video.
    let part = PathBuf::from(format!("{}.part", out.display()));
    std::fs::create_dir_all(out.parent().unwrap()).map_err(|e| e.to_string())?;

    let copy_from = clip.copy_of.as_ref().map(|p| root.join(p));
    let mut cmd = ffmpeg(exe, clip, copy_from.as_deref(), secs, &part);
    let mut child = cmd
        .stdin(if copy_from.is_some() { Stdio::null() } else { Stdio::piped() })
        .spawn()
        .map_err(|e| format!("could not run {}: {e}", exe.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
        let frames = (secs * clip.fps.0 as f64 / clip.fps.1 as f64).round() as usize;
        // Render the next frames while ffmpeg takes the last one.
        let (full_tx, full_rx) = mpsc::sync_channel::<Vec<u16>>(1);
        let (empty_tx, empty_rx) = mpsc::channel::<Vec<u16>>();
        std::thread::scope(|s| {
            s.spawn(move || {
                for frame in full_rx {
                    // On failure ffmpeg has quit; its exit status is reported below.
                    if stdin.write_all(bytemuck::cast_slice(&frame)).is_err() { break; }
                    let _ = empty_tx.send(frame);
                }
            });
            for frame in 0..frames {
                let mut buf = empty_rx.try_recv().unwrap_or_default();
                render(clip, frame, &mut buf);
                if full_tx.send(buf).is_err() { break; }
            }
            drop(full_tx);
        });
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(format!("ffmpeg failed ({status})"));
    }
    std::fs::rename(&part, &out).map_err(|e| e.to_string())
}

// ── main ──────────────────────────────────────────────────────────────────────

const HELP: &str = "\
Generates sample videos for testing equirect. Needs ffmpeg.

  cargo run --release --example make-test-videos -- [options] [filter...]

Only videos whose path contains one of the filters are made (default: all).
Videos that already exist are skipped.

  --list            list the videos and exit
  --out <dir>       output folder (default: test-videos)
  --seconds <n>     length of each video (default: 10)
  --ffmpeg <path>   ffmpeg to use (default: the one on the PATH)
  --force           remake videos that already exist

WARNING: tearing/flash-* flash black and white at 60 fps. Don't play them if
you are sensitive to flashing light, and don't play them in a headset.";

fn main() -> ExitCode {
    let (mut root, mut exe) = (PathBuf::from("test-videos"), PathBuf::from("ffmpeg"));
    let (mut secs, mut list, mut force) = (10.0_f64, false, false);
    let mut filters: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_default();
        match arg.as_str() {
            "-h" | "--help" => { println!("{HELP}"); return ExitCode::SUCCESS; }
            "--list" => list = true,
            "--force" => force = true,
            "--out" => root = value().into(),
            "--ffmpeg" => exe = value().into(),
            "--seconds" => match value().parse() {
                Ok(n) if n > 0.0 => secs = n,
                _ => { eprintln!("--seconds needs a number above 0"); return ExitCode::FAILURE; }
            },
            _ if arg.starts_with('-') => { eprintln!("unknown option {arg}\n\n{HELP}"); return ExitCode::FAILURE; }
            _ => filters.push(arg),
        }
    }

    let all = clips();
    let matches = |c: &Clip| filters.is_empty() || filters.iter().any(|f| c.path.contains(f.as_str()));
    // A remuxed video also needs the one it copies.
    let wanted: HashSet<&str> = all.iter().filter(|c| matches(c))
        .flat_map(|c| [Some(c.path.as_str()), c.copy_of.as_deref()]).flatten().collect();
    let wanted: Vec<&Clip> = all.iter().filter(|c| wanted.contains(c.path.as_str())).collect();
    if wanted.is_empty() { eprintln!("no video matches; try --list"); return ExitCode::FAILURE; }

    let mut failed = 0;
    for (i, clip) in wanted.iter().enumerate() {
        let (w, h) = clip.size;
        let fps = clip.fps.0 as f64 / clip.fps.1 as f64;
        print!("[{}/{}] {} ({w}x{h}, {fps:.5} fps)", i + 1, wanted.len(), clip.path);
        if list { println!(); continue; }
        if !force && root.join(&clip.path).exists() { println!(" exists"); continue; }
        let _ = std::io::stdout().flush();
        let start = std::time::Instant::now();
        match make(&exe, clip, &root, secs) {
            Ok(()) => println!(" {:.0} s", start.elapsed().as_secs_f32()),
            Err(e) => { println!(" FAILED: {e}"); failed += 1; }
        }
    }
    if failed > 0 { eprintln!("{failed} failed"); return ExitCode::FAILURE; }
    ExitCode::SUCCESS
}
