//! GIF и видео через Media Foundation — декодер, встроенный в Windows
//! (H.264/HEVC, аппаратное декодирование), без FFmpeg и без DLL.
//!
//! GIF в Telegram — это короткий MP4 без звука, который крутится по кругу.
//! Декодировать его на каждом круге дорого (конвейер Media Foundation стоит
//! ~1–2 мс процессора на кадр даже с видеочипом), поэтому GIF декодируется
//! один раз — сразу в размер показа (масштабирует видеопроцессор Windows) — и
//! кадры в NV12, сжатые LZ4, уходят в тот же кэш, что и анимированные
//! стикеры. Проигрывание — распаковка и перевод в RGB (~0,2 мс на кадр).
//!
//! Источники больше 720p декодирует видеочип (D3D11): программно такой кадр
//! стоит в 8 раз больше процессора. Меньшие — программно: так быстрее по
//! времени (нет ожидания видеочипа на каждом кадре).
//!
//! В той же очереди отрисовываются видеостикеры (`webm.rs`): по одному.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    ID3D11Multithread,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{HSTRING, Interface};

use crate::anim::Frames;
use crate::tg::{Event, EventSink};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// С какого размера (по длинной стороне) декодирует видеочип.
const HW_FROM: u32 = 720;
/// Предел несжатых кадров одной GIF (NV12). Длинные GIF играют с пропуском кадров.
const CLIP_BUDGET: usize = 32 << 20;
/// Частота проигрывания — как у стикеров.
const MAX_FPS: f32 = crate::anim::MAX_FPS;

/// Что декодировать.
enum Kind {
    /// GIF: вписать в `max_w`×`max_h` физических пикселей.
    Gif { max_w: u32, max_h: u32 },
    /// Видеостикер (WebM VP9): квадрат `px`×`px`.
    Sticker { px: u32 },
}

/// Задание: медиа сообщения `id` из файла `path`.
struct Job {
    chat: i64,
    id: i32,
    path: PathBuf,
    kind: Kind,
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
}

static QUEUE: OnceLock<Arc<Queue>> = OnceLock::new();

/// Декодировать GIF в фоне; кадры придут событием [`Event::Anim`].
/// Задания обрабатываются по одному, последние запрошенные — первыми
/// (строки, которые появились на экране только что).
pub fn decode_gif(chat: i64, id: i32, path: PathBuf, max_w: u32, max_h: u32, sink: EventSink) {
    enqueue(Job { chat, id, path, kind: Kind::Gif { max_w, max_h } }, sink);
}

/// Отрисовать видеостикер в фоне — в той же очереди, что и GIF: декодер VP9
/// сам распараллеливает кадр, а несколько стикеров одновременно только
/// мешали бы друг другу.
pub fn render_sticker(chat: i64, id: i32, path: PathBuf, px: u32, sink: EventSink) {
    enqueue(Job { chat, id, path, kind: Kind::Sticker { px } }, sink);
}

fn enqueue(job: Job, sink: EventSink) {
    let q = QUEUE.get_or_init(|| {
        let q = Arc::new(Queue { jobs: Mutex::new(Vec::new()), cv: Condvar::new() });
        let worker = q.clone();
        let _ = std::thread::Builder::new().name("video".into()).spawn(move || run(worker, sink));
        q
    });
    let mut jobs = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
    jobs.retain(|j| (j.chat, j.id) != (job.chat, job.id));
    jobs.push(job);
    q.cv.notify_one();
}

fn run(q: Arc<Queue>, sink: EventSink) {
    // Media Foundation нужен только для GIF; видеостикеры декодируются без него.
    let mf = startup();
    if !mf {
        log::warn!("video: Media Foundation недоступен — GIF не будут играть");
    }
    let mut hw = Hw::Untried;
    loop {
        let job = {
            let mut jobs = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = jobs.pop() {
                    break j;
                }
                jobs = q.cv.wait(jobs).unwrap_or_else(|e| e.into_inner());
            }
        };
        let frames = match job.kind {
            Kind::Gif { max_w, max_h } if mf => {
                let _span = crate::perf::Span::new("gif.decode", job.id as usize);
                decode_clip(&job.path, max_w, max_h, &mut hw).map_err(|e| e.to_string())
            }
            Kind::Gif { .. } => Err("Media Foundation недоступен".into()),
            Kind::Sticker { px } => std::fs::read(&job.path)
                .ok()
                .and_then(|data| crate::webm::render_webm(&data, px))
                .ok_or_else(|| "видеостикер не декодировался".to_string()),
        };
        match frames {
            Ok(frames) => sink.send(Event::Anim { chat: job.chat, id: job.id, frames: Arc::new(frames) }),
            Err(e) => log::warn!("media {}/{}: {e}", job.chat, job.id),
        }
    }
}

/// COM и Media Foundation для текущего потока.
fn startup() -> bool {
    // SAFETY: инициализация COM/MF для этого потока; повторный вызов безопасен.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() && MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok() }
}

/// Видеочип для декодирования (создаётся при первом большом видео).
enum Hw {
    Untried,
    Ready(IMFDXGIDeviceManager),
    Unavailable,
}

impl Hw {
    fn manager(&mut self) -> Option<&IMFDXGIDeviceManager> {
        if matches!(self, Hw::Untried) {
            *self = match create_dxgi_manager() {
                Ok(m) => Hw::Ready(m),
                Err(e) => {
                    log::info!("video: аппаратное декодирование недоступно ({e})");
                    Hw::Unavailable
                }
            };
        }
        match self {
            Hw::Ready(m) => Some(m),
            _ => None,
        }
    }
}

fn create_dxgi_manager() -> windows::core::Result<IMFDXGIDeviceManager> {
    // SAFETY: стандартная последовательность создания D3D11-устройства для Media Foundation.
    unsafe {
        let mut dev = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            None,
        )?;
        let dev = dev.ok_or_else(windows::core::Error::empty)?;
        // Декодер обращается к устройству из своих потоков.
        let _ = dev.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        let (mut token, mut mgr) = (0u32, None);
        MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
        let mgr = mgr.ok_or_else(windows::core::Error::empty)?;
        mgr.ResetDevice(&dev, token)?;
        Ok(mgr)
    }
}

/// Открыть файл с видеопроцессором (перевод цвета и масштабирование);
/// с `hw` — декодирование видеочипом.
fn open(path: &Path, hw: Option<&IMFDXGIDeviceManager>) -> windows::core::Result<IMFSourceReader> {
    // SAFETY: вызовы Media Foundation с корректными аргументами.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 3)?;
        let attrs = attrs.ok_or_else(windows::core::Error::empty)?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        if let Some(m) = hw {
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, m)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), &attrs)?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(VIDEO, true)?;
        Ok(reader)
    }
}

/// Вписать `w`×`h` в `max_w`×`max_h` без увеличения; стороны чётные (NV12).
fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let scale = (max_w as f64 / w.max(1) as f64).min(max_h as f64 / h.max(1) as f64).min(1.0);
    let even = |x: f64| ((x.round() as u32) & !1).max(2);
    (even(w as f64 * scale), even(h as f64 * scale))
}

/// Декодировать весь клип в кадры NV12 размером не больше `max_w`×`max_h`.
fn decode_clip(path: &Path, max_w: u32, max_h: u32, hw: &mut Hw) -> anyhow::Result<Frames> {
    // SAFETY: вызовы Media Foundation; буфер кадра читается только между Lock и Unlock.
    unsafe {
        let mut reader = open(path, None)?;
        let native = reader.GetNativeMediaType(VIDEO, 0)?;
        let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (nw, nh) = ((size >> 32) as u32, size as u32);
        let rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(30 << 32 | 1);
        let fps = match ((rate >> 32) as f32, (rate & 0xffff_ffff) as f32) {
            (n, d) if n > 0.0 && d > 0.0 => (n / d).clamp(1.0, 120.0),
            _ => 30.0,
        };
        // Матрица цвета: из файла, иначе по размеру (HD — BT.709, как принято).
        let bt709 = match native.GetUINT32(&MF_MT_YUV_MATRIX) {
            Ok(m) => m == MFVideoTransferMatrix_BT709.0 as u32,
            Err(_) => nh >= 720,
        };
        if nw.max(nh) > HW_FROM
            && let Some(m) = hw.manager()
            && let Ok(r) = open(path, Some(m))
        {
            reader = r;
        }
        let (w, h) = fit(nw, nh, max_w, max_h);
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        reader.SetCurrentMediaType(VIDEO, None, &mt)?;

        let frame = (w * h * 3 / 2) as usize;
        let mut step = (fps / MAX_FPS).round().max(1.0) as usize;
        let (mut frames, mut raw, mut k) = (Vec::new(), 0usize, 0usize);
        let mut packed = vec![0u8; frame];
        loop {
            let (mut flags, mut sample) = (0u32, None);
            reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            let Some(sample) = sample else { continue };
            k += 1;
            if (k - 1) % step != 0 {
                continue;
            }
            let buf = sample.ConvertToContiguousBuffer()?;
            let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
            buf.Lock(&mut p, None, Some(&mut len))?;
            let ok = copy_nv12(std::slice::from_raw_parts(p, len as usize), w as usize, h as usize, &mut packed);
            buf.Unlock()?;
            if !ok {
                continue;
            }
            frames.push(lz4_flex::block::compress(&packed));
            raw += frame;
            // Не влезаем в бюджет — оставляем каждый второй кадр и дальше берём реже.
            if raw > CLIP_BUDGET {
                frames = frames.into_iter().step_by(2).collect();
                raw = frames.len() * frame;
                step *= 2;
            }
        }
        anyhow::ensure!(!frames.is_empty(), "в файле нет кадров");
        Ok(Frames::nv12(w, h, 1000.0 * step as f32 / fps, frames, bt709))
    }
}

/// Скопировать кадр NV12 из буфера Media Foundation в плотный `out` (строки
/// подряд, без выравнивания). Буфер может быть с шагом строки больше ширины.
fn copy_nv12(src: &[u8], w: usize, h: usize, out: &mut [u8]) -> bool {
    if src.len() == out.len() {
        out.copy_from_slice(src);
        return true;
    }
    // Шаг строки: Y — h строк, UV — h/2 строк того же шага.
    let pitch = src.len() * 2 / (h * 3);
    if pitch < w || pitch * (h + h / 2) > src.len() {
        return false;
    }
    for row in 0..h + h / 2 {
        out[row * w..(row + 1) * w].copy_from_slice(&src[row * pitch..row * pitch + w]);
    }
    true
}

/// Первый кадр видео в RGB (для превью в демо-режиме).
pub fn poster(path: &Path, max_w: u32, max_h: u32) -> Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>> {
    startup().then_some(())?;
    let frames = {
        let mut hw = Hw::Unavailable;
        decode_clip(path, max_w, max_h, &mut hw).ok()?
    };
    let img = frames.image(0)?;
    img.to_rgb8()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_even_sizes_and_never_upscales() {
        assert_eq!(fit(480, 360, 360, 380), (360, 270));
        assert_eq!(fit(320, 240, 720, 760), (320, 240));
        assert_eq!(fit(1280, 720, 361, 380), (360, 202));
    }

    #[test]
    fn copies_padded_frames() {
        // 4×2 с шагом строки 8.
        let (w, h, pitch) = (4, 2, 8);
        let mut src = vec![0u8; pitch * 3];
        for row in 0..3 {
            for x in 0..w {
                src[row * pitch + x] = (row * 10 + x) as u8;
            }
        }
        let mut out = vec![0u8; w * h * 3 / 2];
        assert!(copy_nv12(&src, w, h, &mut out));
        assert_eq!(out, [0, 1, 2, 3, 10, 11, 12, 13, 20, 21, 22, 23]);
    }

    /// Демо-GIF: декодируется, кадры меняются. Время и размер — в выводе.
    #[test]
    fn decodes_demo_gif() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/demo-gif.mp4");
        assert!(startup());
        let t = std::time::Instant::now();
        let frames = decode_clip(&path, 360, 380, &mut Hw::Unavailable).expect("decode");
        let took = t.elapsed();
        assert!(frames.len() > 10);
        let a = frames.image(0).unwrap().to_rgb8().unwrap();
        let b = frames.image(frames.len() / 2).unwrap().to_rgb8().unwrap();
        assert_ne!(a.as_bytes(), b.as_bytes());
        let t = std::time::Instant::now();
        for i in 0..frames.len() {
            std::hint::black_box(frames.image(i));
        }
        println!("frame to image: {:.3} ms", t.elapsed().as_secs_f64() * 1000.0 / frames.len() as f64);
        println!(
            "demo gif: {} frames, {} ms/frame, decoded in {took:?}, {} KB compressed",
            frames.len(),
            frames.frame_ms(),
            frames.bytes / 1024
        );
    }
}
