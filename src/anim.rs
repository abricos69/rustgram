//! Анимированные стикеры: Lottie (TGS = Lottie в gzip) рендерит ThorVG.
//!
//! Кадры рендерятся один раз в фоне в размер показа, сжимаются LZ4 и хранятся
//! в памяти. Проигрывание — это только распаковка кадра (~0,1 мс), а не рендер
//! векторной графики. Так же устроен Telegram Desktop.

use std::ffi::c_char;
use std::io::Read;
use std::sync::{Mutex, Once};

use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use thorvg_sys as tvg;

/// Частота проигрывания: стикеры Telegram сделаны в 60 к/с, но 30 почти не
/// отличить на глаз, а памяти и процессора уходит вдвое меньше.
pub const MAX_FPS: f32 = 30.0;

/// Как хранятся пиксели кадров.
#[derive(Clone, Copy, PartialEq)]
enum Pixels {
    /// Премультиплицированный RGBA (стикеры: нужна прозрачность).
    Rgba,
    /// NV12 (GIF и видео): вдвое компактнее RGBA, в RGB переводится при показе.
    Nv12 { bt709: bool },
}

/// Готовые кадры анимации (каждый сжат LZ4).
pub struct Frames {
    w: u32,
    h: u32,
    fps: f32,
    pixels: Pixels,
    frames: Vec<Vec<u8>>,
    /// Сжатый размер всех кадров.
    pub bytes: usize,
}

thread_local! {
    /// Распакованный NV12-кадр (переиспользуется, чтобы не выделять память на каждый кадр).
    static NV12: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Frames {
    /// Кадры RGBA с премультипликацией (видеостикеры), уже сжатые LZ4.
    pub fn rgba(w: u32, h: u32, frame_ms: f32, frames: Vec<Vec<u8>>) -> Self {
        let bytes = frames.iter().map(Vec::len).sum();
        Self { w, h, fps: 1000.0 / frame_ms.max(1.0), pixels: Pixels::Rgba, frames, bytes }
    }

    /// Кадры видео в NV12 (`w`, `h` чётные), уже сжатые LZ4.
    pub fn nv12(w: u32, h: u32, frame_ms: f32, frames: Vec<Vec<u8>>, bt709: bool) -> Self {
        let bytes = frames.iter().map(Vec::len).sum();
        Self { w, h, fps: 1000.0 / frame_ms.max(1.0), pixels: Pixels::Nv12 { bt709 }, frames, bytes }
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Длительность кадра, мс.
    pub fn frame_ms(&self) -> i32 {
        (1000.0 / self.fps).round() as i32
    }

    /// Распаковать кадр в картинку для Slint.
    pub fn image(&self, i: usize) -> Option<Image> {
        let data = self.frames.get(i % self.frames.len().max(1))?;
        match self.pixels {
            Pixels::Rgba => {
                let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(self.w, self.h);
                lz4_flex::block::decompress_into(data, buf.make_mut_bytes()).ok()?;
                Some(Image::from_rgba8_premultiplied(buf))
            }
            Pixels::Nv12 { bt709 } => NV12.with(|yuv| {
                let (w, h) = (self.w as usize, self.h as usize);
                let mut yuv = yuv.borrow_mut();
                yuv.resize(w * h * 3 / 2, 0);
                lz4_flex::block::decompress_into(data, &mut yuv).ok()?;
                let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(self.w, self.h);
                nv12_to_rgb(&yuv, w, h, bt709, buf.make_mut_bytes());
                Some(Image::from_rgb8(buf))
            }),
        }
    }
}

/// NV12 (ограниченный диапазон 16–235) → RGB, BT.601 или BT.709.
/// `yuvutils-rs` (AVX2/SSE): ~0,02 мс на кадр 360×270 против ~0,4 мс простым циклом.
pub fn nv12_to_rgb(src: &[u8], w: usize, h: usize, bt709: bool, out: &mut [u8]) {
    use yuvutils_rs::{YuvBiPlanarImage, YuvConversionMode, YuvRange, YuvStandardMatrix};
    let (luma, chroma) = src.split_at(w * h);
    let img = YuvBiPlanarImage {
        y_plane: luma,
        y_stride: w as u32,
        uv_plane: chroma,
        uv_stride: w as u32,
        width: w as u32,
        height: h as u32,
    };
    let matrix = if bt709 { YuvStandardMatrix::Bt709 } else { YuvStandardMatrix::Bt601 };
    let _ = yuvutils_rs::yuv_nv12_to_rgb(&img, out, w as u32 * 3, YuvRange::Limited, matrix, YuvConversionMode::Balanced);
}

/// TGS-стикер (gzip + Lottie JSON) → кадры размером не больше `size`×`size`.
pub fn render_tgs(gz: &[u8], size: u32) -> Option<Frames> {
    let mut json = Vec::with_capacity(gz.len() * 8);
    flate2::read::GzDecoder::new(gz).read_to_end(&mut json).ok()?;
    render_lottie(&json, size)
}

/// ThorVG инициализируется один раз; рендер идёт без его внутренних потоков
/// (параллелизм — наш, на уровне стикеров), поэтому вызовы сериализуются.
static ENGINE: Once = Once::new();
static LOCK: Mutex<()> = Mutex::new(());

fn ok(r: tvg::Tvg_Result) -> bool {
    r == tvg::Tvg_Result::TVG_RESULT_SUCCESS
}

/// Lottie JSON → кадры размером не больше `size`×`size` (пропорции сохраняются).
pub fn render_lottie(json: &[u8], size: u32) -> Option<Frames> {
    let _span = crate::perf::Span::new("anim.render", json.len());
    ENGINE.call_once(|| unsafe {
        tvg::tvg_engine_init(0);
    });
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: все объекты ThorVG создаются и освобождаются в этой функции,
    // буфер кадра живёт дольше холста, вызовы сериализованы через LOCK.
    unsafe {
        let anim = tvg::tvg_animation_new();
        if anim.is_null() {
            return None;
        }
        let result = render_with(anim, json, size);
        tvg::tvg_animation_del(anim);
        result
    }
}

unsafe fn render_with(anim: tvg::Tvg_Animation, json: &[u8], size: u32) -> Option<Frames> {
    unsafe {
        let pic = tvg::tvg_animation_get_picture(anim);
        let mime = c"lottie+json";
        let loaded = tvg::tvg_picture_load_data(
            pic,
            json.as_ptr() as *const c_char,
            json.len() as u32,
            mime.as_ptr(),
            std::ptr::null(),
            true,
        );
        if !ok(loaded) {
            return None;
        }
        let (mut pw, mut ph) = (0f32, 0f32);
        tvg::tvg_picture_get_size(pic, &mut pw, &mut ph);
        if pw <= 0.0 || ph <= 0.0 {
            return None;
        }
        let scale = size as f32 / pw.max(ph);
        let w = ((pw * scale).round() as u32).max(1);
        let h = ((ph * scale).round() as u32).max(1);
        tvg::tvg_picture_set_size(pic, w as f32, h as f32);

        let (mut total, mut duration) = (0f32, 0f32);
        tvg::tvg_animation_get_total_frame(anim, &mut total);
        tvg::tvg_animation_get_duration(anim, &mut duration);
        let total = total.max(1.0) as usize;
        let native_fps = if duration > 0.0 { total as f32 / duration } else { 60.0 };
        let step = (native_fps / MAX_FPS).round().max(1.0) as usize;
        let fps = native_fps / step as f32;

        let canvas = tvg::tvg_swcanvas_create(tvg::Tvg_Engine_Option::TVG_ENGINE_OPTION_DEFAULT);
        if canvas.is_null() {
            return None;
        }
        let mut buf = vec![0u32; (w * h) as usize];
        let target = tvg::tvg_swcanvas_set_target(
            canvas,
            buf.as_mut_ptr(),
            w,
            w,
            h,
            tvg::Tvg_Colorspace::TVG_COLORSPACE_ABGR8888,
        );
        if !ok(target) || !ok(tvg::tvg_canvas_add(canvas, pic)) {
            tvg::tvg_canvas_destroy(canvas);
            return None;
        }
        let mut frames = Vec::with_capacity(total / step + 1);
        let mut bytes = 0;
        for f in (0..total).step_by(step) {
            tvg::tvg_animation_set_frame(anim, f as f32);
            tvg::tvg_canvas_update(canvas);
            tvg::tvg_canvas_draw(canvas, true);
            tvg::tvg_canvas_sync(canvas);
            // ABGR8888 в little-endian — это байты R, G, B, A подряд.
            let raw = std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len() * 4);
            let packed = lz4_flex::block::compress(raw);
            bytes += packed.len();
            frames.push(packed);
        }
        // Картинкой владеет анимация: убираем её с холста до его удаления.
        tvg::tvg_canvas_remove(canvas, pic);
        tvg::tvg_canvas_destroy(canvas);
        drop(buf);
        Some(Frames { w, h, fps, pixels: Pixels::Rgba, frames, bytes })
    }
}

/// Простая анимация Lottie для демо-режима: вращающийся квадрат со сменой цвета
/// и прыгающий круг. `seed` меняет цвета и скорость.
pub fn demo_lottie(seed: u32) -> String {
    let hue = [(0.53, 0.45, 0.88), (0.95, 0.45, 0.55), (0.35, 0.78, 0.55), (0.98, 0.72, 0.25)];
    let (r1, g1, b1) = hue[(seed % 4) as usize];
    let (r2, g2, b2) = hue[((seed + 1) % 4) as usize];
    let len = 90 + (seed % 3) * 30;
    let half = len / 2;
    let ease = r#""i":{"x":[0.42],"y":[1]},"o":{"x":[0.58],"y":[0]}"#;
    let ease3 = r#""i":{"x":[0.42,0.42,0.42],"y":[1,1,1]},"o":{"x":[0.58,0.58,0.58],"y":[0,0,0]}"#;
    let tr = r#"{"ty":"tr","p":{"a":0,"k":[0,0]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]},"r":{"a":0,"k":0},"o":{"a":0,"k":100}}"#;
    format!(
        r#"{{"v":"5.5.2","fr":60,"ip":0,"op":{len},"w":512,"h":512,"nm":"demo","ddd":0,"assets":[],"layers":[
{{"ddd":0,"ind":1,"ty":4,"nm":"ball","sr":1,"ao":0,"ip":0,"op":{len},"st":0,"bm":0,
 "ks":{{"o":{{"a":0,"k":100}},"r":{{"a":0,"k":0}},"a":{{"a":0,"k":[0,0,0]}},"s":{{"a":0,"k":[100,100,100]}},
  "p":{{"a":1,"k":[{{"t":0,"s":[256,140,0],{ease3}}},{{"t":{half},"s":[256,380,0],{ease3}}},{{"t":{len},"s":[256,140,0]}}]}}}},
 "shapes":[{{"ty":"gr","nm":"g","it":[{{"ty":"el","nm":"e","d":1,"s":{{"a":0,"k":[110,110]}},"p":{{"a":0,"k":[0,0]}}}},
  {{"ty":"fl","nm":"f","c":{{"a":0,"k":[{r2},{g2},{b2},1]}},"o":{{"a":0,"k":100}},"r":1}},{tr}]}}]}},
{{"ddd":0,"ind":2,"ty":4,"nm":"square","sr":1,"ao":0,"ip":0,"op":{len},"st":0,"bm":0,
 "ks":{{"o":{{"a":0,"k":100}},"a":{{"a":0,"k":[0,0,0]}},"p":{{"a":0,"k":[256,256,0]}},
  "s":{{"a":1,"k":[{{"t":0,"s":[100,100,100],{ease3}}},{{"t":{half},"s":[70,70,100],{ease3}}},{{"t":{len},"s":[100,100,100]}}]}},
  "r":{{"a":1,"k":[{{"t":0,"s":[0],{ease}}},{{"t":{len},"s":[360]}}]}}}},
 "shapes":[{{"ty":"gr","nm":"g","it":[{{"ty":"rc","nm":"r","d":1,"s":{{"a":0,"k":[300,300]}},"p":{{"a":0,"k":[0,0]}},"r":{{"a":0,"k":60}}}},
  {{"ty":"fl","nm":"f","o":{{"a":0,"k":100}},"r":1,"c":{{"a":1,"k":[{{"t":0,"s":[{r1},{g1},{b1},1],{ease}}},{{"t":{half},"s":[{r2},{g2},{b2},1],{ease}}},{{"t":{len},"s":[{r1},{g1},{b1},1]}}]}}}},{tr}]}}]}}
]}}"#
    )
}

/// TGS (gzip) из Lottie JSON — для демо-данных.
pub fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = enc.write_all(data);
    enc.finish().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_colors() {
        // 2×2: белый, чёрный, красный (BT.601) — по одному цвету на кадр.
        let cases = [((235, 128, 128), (255, 255, 255)), ((16, 128, 128), (0, 0, 0)), ((81, 90, 240), (255, 0, 0))];
        for ((y, u, v), (r, g, b)) in cases {
            let src = [y, y, y, y, u, v];
            let mut out = [0u8; 12];
            nv12_to_rgb(&src, 2, 2, false, &mut out);
            for p in out.chunks(3) {
                for (got, want) in p.iter().zip([r, g, b]) {
                    assert!((*got as i32 - want as i32).abs() <= 2, "{p:?} vs {:?}", (r, g, b));
                }
            }
        }
    }

    #[test]
    fn renders_demo_sticker() {
        let tgs = gzip(demo_lottie(1).as_bytes());
        let t = std::time::Instant::now();
        let frames = render_tgs(&tgs, 192).expect("render");
        let took = t.elapsed();
        assert_eq!(frames.len(), 60); // 120 кадров при 60 к/с → 60 кадров при 30 к/с
        assert_eq!(frames.frame_ms(), 33);
        assert!(frames.image(0).is_some() && frames.image(59).is_some());
        // Кадры не пустые и меняются со временем.
        let opaque = |i: usize| {
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(frames.w, frames.h);
            lz4_flex::block::decompress_into(&frames.frames[i], buf.make_mut_bytes()).unwrap();
            if let Ok(dir) = std::env::var("RUSTGRAM_DUMP") {
                let _ = image::save_buffer(
                    format!("{dir}/frame{i}.png"),
                    buf.as_bytes(),
                    frames.w,
                    frames.h,
                    image::ExtendedColorType::Rgba8,
                );
            }
            buf.as_slice().iter().filter(|p| p.a > 0).count()
        };
        let (a, b) = (opaque(0), opaque(30));
        println!("opaque pixels: frame 0 = {a}, frame 30 = {b}");
        assert!(a > 1000 && b > 1000 && a != b);
        let raw = 192 * 192 * 4 * frames.len();
        println!(
            "demo sticker 192 px: {} frames in {took:?}, {} KB compressed ({:.0}% of raw)",
            frames.len(),
            frames.bytes / 1024,
            frames.bytes as f64 * 100.0 / raw as f64
        );
    }
}
