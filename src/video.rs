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
//! В той же очереди отрисовываются видеостикеры (`webm.rs`) и превью кружков
//! (первый кадр): по одному. Сами кружки играют потоком ([`Stream`], `round.rs`).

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

use slint::{Rgba8Pixel, SharedPixelBuffer};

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
    /// Превью кружка: первый кадр, `px` по короткой стороне.
    Poster { px: u32 },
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

/// Первый кадр кружка в фоне; придёт событием [`Event::Image`].
pub fn round_poster(chat: i64, id: i32, path: PathBuf, px: u32, sink: EventSink) {
    enqueue(Job { chat, id, path, kind: Kind::Poster { px } }, sink);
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
        if let Kind::Poster { px } = job.kind {
            let buf = mf.then(|| first_frame(&job.path, px)).flatten();
            match buf {
                Some(buf) => sink.send(Event::Image { chat: job.chat, id: job.id, buf }),
                None => log::warn!("media {}/{}: превью кружка не декодировалось", job.chat, job.id),
            }
            continue;
        }
        let frames = match job.kind {
            Kind::Poster { .. } => unreachable!(),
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
pub fn startup() -> bool {
    // SAFETY: инициализация COM/MF для этого потока; повторный вызов безопасен.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() && MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok() }
}

/// Видеочип для декодирования (создаётся при первом большом видео).
pub enum Hw {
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

/// Размер, частота кадров и матрица цвета видеопотока.
struct Native {
    w: u32,
    h: u32,
    fps: f32,
    bt709: bool,
}

fn native(reader: &IMFSourceReader) -> windows::core::Result<Native> {
    // SAFETY: чтение атрибутов типа потока.
    unsafe {
        let native = reader.GetNativeMediaType(VIDEO, 0)?;
        let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((size >> 32) as u32, size as u32);
        let rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(30 << 32 | 1);
        let fps = match ((rate >> 32) as f32, (rate & 0xffff_ffff) as f32) {
            (n, d) if n > 0.0 && d > 0.0 => (n / d).clamp(1.0, 120.0),
            _ => 30.0,
        };
        // Матрица цвета: из файла, иначе по размеру (HD — BT.709, как принято).
        let bt709 = match native.GetUINT32(&MF_MT_YUV_MATRIX) {
            Ok(m) => m == MFVideoTransferMatrix_BT709.0 as u32,
            Err(_) => h >= 720,
        };
        Ok(Native { w, h, fps, bt709 })
    }
}

/// Кадры на выходе — NV12 размером `w`×`h` (масштабирует видеопроцессор Windows).
fn output_nv12(reader: &IMFSourceReader, w: u32, h: u32) -> windows::core::Result<()> {
    // SAFETY: вызовы Media Foundation с корректными аргументами.
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        reader.SetCurrentMediaType(VIDEO, None, &mt)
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
        let Native { w: nw, h: nh, fps, bt709 } = native(&reader)?;
        if nw.max(nh) > HW_FROM
            && let Some(m) = hw.manager()
            && let Ok(r) = open(path, Some(m))
        {
            reader = r;
        }
        let (w, h) = fit(nw, nh, max_w, max_h);
        output_nv12(&reader, w, h)?;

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

// ═══════════════════════════ поток кадров ═══════════════════════════

/// Декодированный кадр потока: время показа и данные Media Foundation.
pub struct Frame {
    pub pts_ms: u32,
    sample: IMFSample,
}

/// Раскладка кадра декодера: выделенная высота и видимая область (декодер
/// H.264 выравнивает размер до 16 и сообщает, что показывать).
#[derive(Clone, Copy, Debug)]
struct Layout {
    alloc_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

/// Видео потоком, кадр за кадром, без кэша кадров (кружки длятся до минуты).
///
/// Кадры берутся прямо из декодера — NV12 в исходном размере, без видеопроцессора
/// Windows: в реальном темпе он добавлял ~0,4 мс процессора на кадр и +13 МБ памяти.
/// Видеочип не используется: процессора вдвое меньше, но D3D11 стоит +50 МБ памяти.
/// Объект живёт в одном потоке.
pub struct Stream {
    reader: IMFSourceReader,
    layout: Layout,
    pub bt709: bool,
    /// Длительность кадра, мс.
    pub frame_ms: u32,
    nv12: Vec<u8>,
}

impl Stream {
    pub fn open(path: &Path) -> windows::core::Result<Stream> {
        // SAFETY: вызовы Media Foundation с корректными аргументами.
        // Режим низкой задержки (MF_LOW_LATENCY) экономит ~9 МБ, но отдаёт кадры
        // с B-кадрами в порядке декодирования, а не показа, — не подходит.
        let plain = unsafe {
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
            r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            r.SetStreamSelection(VIDEO, true)?;
            r
        };
        let n = native(&plain)?;
        // NV12 прямо из декодера; если не умеет (например, 10-битное видео) —
        // через видеопроцессор.
        let reader = match output_nv12_native(&plain) {
            Ok(()) => plain,
            Err(_) => {
                let r = open(path, None)?;
                output_nv12(&r, n.w & !1, n.h & !1)?;
                r
            }
        };
        let layout = layout(&reader)?;
        let frame_ms = (1000.0 / n.fps).round() as u32;
        Ok(Stream { reader, layout, bt709: n.bt709, frame_ms, nv12: Vec::new() })
    }

    /// Следующий кадр; `None` — видео кончилось.
    pub fn read(&mut self) -> windows::core::Result<Option<Frame>> {
        // SAFETY: синхронное чтение кадра из Media Foundation.
        unsafe {
            loop {
                let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
                self.reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                    // Декодер узнал настоящий размер из потока.
                    self.layout = layout(&self.reader)?;
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    return Ok(None);
                }
                if let Some(sample) = sample {
                    // Время — в единицах по 100 нс.
                    return Ok(Some(Frame { pts_ms: (ts.max(0) / 10_000) as u32, sample }));
                }
            }
        }
    }

    /// Перейти к `ms`: Media Foundation встаёт на ближайший ключевой кадр до
    /// этого места, кадры до `ms` пропускает вызывающий.
    pub fn seek(&mut self, ms: u32) -> windows::core::Result<()> {
        seek_reader(&self.reader, ms)
    }

    /// Видео в просмотрщике: кадры `w`×`h` (вписаны в окно) от видеопроцессора
    /// Windows; источники больше 720p декодирует видеочип — программно кадр
    /// 1080p стоит в разы больше процессора.
    pub fn open_fit(path: &Path, w: u32, h: u32, hw: &mut Hw) -> windows::core::Result<Stream> {
        let probe = open(path, None)?;
        let n = native(&probe)?;
        let reader = match (n.w.max(n.h) > HW_FROM).then(|| hw.manager()).flatten() {
            Some(m) => open(path, Some(m)).unwrap_or(probe),
            None => probe,
        };
        let (w, h) = fit(n.w, n.h, w, h);
        output_nv12(&reader, w, h)?;
        let layout = layout(&reader)?;
        let frame_ms = (1000.0 / n.fps).round() as u32;
        Ok(Stream { reader, layout, bt709: n.bt709, frame_ms, nv12: Vec::new() })
    }

    /// Длительность файла, мс.
    pub fn duration_ms(&self) -> Option<u32> {
        duration_ms(&self.reader)
    }

    /// Видимая часть кадра — плотный NV12 (`w`×`h`, стороны чётные).
    pub fn nv12(&mut self, f: &Frame) -> Option<(&[u8], u32, u32)> {
        let l = self.layout;
        self.nv12.resize((l.w * l.h * 3 / 2) as usize, 0);
        // SAFETY: буфер кадра читается только между Lock и Unlock.
        unsafe {
            let buf = f.sample.ConvertToContiguousBuffer().ok()?;
            let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
            buf.Lock(&mut p, None, Some(&mut len)).ok()?;
            let ok = crop_nv12(std::slice::from_raw_parts(p, len as usize), l, &mut self.nv12);
            let _ = buf.Unlock();
            ok.then_some(())?;
        }
        Some((&self.nv12, l.w, l.h))
    }
}

/// Перемотать источник к `ms`.
pub fn seek_reader(reader: &IMFSourceReader, ms: u32) -> windows::core::Result<()> {
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Variant::VT_I8;
    let mut pos = PROPVARIANT::default();
    // SAFETY: PROPVARIANT типа VT_I8 — время в единицах по 100 нс.
    unsafe {
        let v = &mut pos.Anonymous.Anonymous;
        v.vt = VT_I8;
        v.Anonymous.hVal = ms as i64 * 10_000;
        reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pos)
    }
}

/// Длительность файла по данным источника, мс.
pub fn duration_ms(reader: &IMFSourceReader) -> Option<u32> {
    // SAFETY: MF_PD_DURATION — PROPVARIANT типа VT_UI8 (единицы по 100 нс).
    unsafe {
        let pv = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION).ok()?;
        let ticks = pv.Anonymous.Anonymous.Anonymous.uhVal;
        (ticks > 0).then(|| (ticks / 10_000).min(u32::MAX as u64) as u32)
    }
}

/// Кадры — NV12 в том размере, что отдаёт декодер (без видеопроцессора).
fn output_nv12_native(reader: &IMFSourceReader) -> windows::core::Result<()> {
    // SAFETY: вызовы Media Foundation с корректными аргументами.
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(VIDEO, None, &mt)
    }
}

/// Выделенный размер и видимая область кадров на выходе декодера.
fn layout(reader: &IMFSourceReader) -> windows::core::Result<Layout> {
    // SAFETY: чтение атрибутов типа; MFVideoArea читается из байтов атрибута.
    unsafe {
        let t = reader.GetCurrentMediaType(VIDEO)?;
        let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (aw, ah) = ((size >> 32) as u32, size as u32);
        let mut raw = [0u8; std::mem::size_of::<MFVideoArea>()];
        let (x, y, w, h) = match t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut raw, None) {
            Ok(()) => {
                let a: MFVideoArea = std::ptr::read_unaligned(raw.as_ptr().cast());
                (a.OffsetX.value.max(0) as u32, a.OffsetY.value.max(0) as u32, a.Area.cx.max(0) as u32, a.Area.cy.max(0) as u32)
            }
            Err(_) => (0, 0, aw, ah),
        };
        // NV12: координаты и стороны чётные.
        let (x, y) = (x.min(aw) & !1, y.min(ah) & !1);
        let (w, h) = (w.min(aw - x) & !1, h.min(ah - y) & !1);
        if w == 0 || h == 0 {
            return Err(windows::core::Error::empty());
        }
        Ok(Layout { alloc_h: ah, x, y, w, h })
    }
}

/// Вырезать видимую область кадра NV12 декодера в плотный `out` (`w`×`h`).
/// Шаг строки — по длине буфера: Y — `alloc_h` строк, UV — вдвое меньше.
fn crop_nv12(src: &[u8], l: Layout, out: &mut [u8]) -> bool {
    let rows = (l.alloc_h + l.alloc_h / 2) as usize;
    let pitch = src.len() / rows.max(1);
    let (x, y, w, h) = (l.x as usize, l.y as usize, l.w as usize, l.h as usize);
    if pitch < x + w || l.alloc_h < l.y + l.h {
        return false;
    }
    let uv = l.alloc_h as usize * pitch;
    for row in 0..h {
        out[row * w..(row + 1) * w].copy_from_slice(&src[(y + row) * pitch + x..][..w]);
    }
    for row in 0..h / 2 {
        let at = uv + (y / 2 + row) * pitch + x;
        out[(h + row) * w..(h + row + 1) * w].copy_from_slice(&src[at..][..w]);
    }
    true
}

/// Первый кадр кружка (превью в ленте), `px` по короткой стороне.
fn first_frame(path: &Path, px: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let _span = crate::perf::Span::new("round.poster", px as usize);
    let mut s = Stream::open(path).ok()?;
    let f = s.read().ok()??;
    let bt709 = s.bt709;
    let (nv12, w, h) = s.nv12(&f)?;
    Some(crate::player::Composer::default().frame(nv12, w, h, bt709, px, None))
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

    /// Демо-кружок: кадры идут по времени, перемотка встаёт рядом с нужным местом.
    #[test]
    fn streams_and_seeks_demo_round() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/demo-round.mp4");
        assert!(startup());
        let mut s = Stream::open(&path).expect("open");
        let mut c = crate::player::Composer::default();
        let t = std::time::Instant::now();
        let mut n = 0;
        let mut last = None;
        while let Some(f) = s.read().unwrap() {
            assert!(last.is_none_or(|l| f.pts_ms > l));
            last = Some(f.pts_ms);
            if n % 30 == 0 {
                let bt709 = s.bt709;
                let (nv12, w, h) = s.nv12(&f).unwrap();
                assert_eq!((w, h), (384, 384));
                let img = c.frame(nv12, w, h, bt709, 240, Some(0.5));
                assert_eq!((img.width(), img.height()), (240, 240));
            }
            n += 1;
        }
        let took = t.elapsed();
        assert!(n >= 300, "{n} кадров");
        s.seek(6_000).unwrap();
        let f = s.read().unwrap().unwrap();
        assert!(f.pts_ms <= 6_000 && f.pts_ms + 3_100 > 6_000, "после перемотки {} мс", f.pts_ms);
        println!("demo round: {n} frames streamed in {took:?} ({:.2} ms/frame)", took.as_secs_f64() * 1000.0 / n as f64);
        assert!(first_frame(&path, 240).is_some());
    }

    /// Цена декодирования кружка в реальном темпе (кадр раз в 33 мс), весь процесс:
    /// `cargo test -- --ignored round_decode_cost --nocapture`.
    #[test]
    #[ignore]
    fn round_decode_cost() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/demo-round.mp4");
        assert!(startup());
        crate::perf::cpu_ms();
        let rss0 = crate::perf::rss_mb();
        let mut s = Stream::open(&path).expect("open");
        let first = s.read().unwrap().unwrap();
        assert!(s.nv12(&first).is_some());
        println!("RSS: {rss0:.0} MB before, {:.0} MB after open + first frame", crate::perf::rss_mb());
        let (cpu, t) = (crate::perf::cpu_ms(), std::time::Instant::now());
        let mut n = 0;
        // Только Media Foundation: перевод в RGB в отладочной сборке не показателен.
        while let Some(_f) = s.read().unwrap() {
            n += 1;
            std::thread::sleep(std::time::Duration::from_millis(s.frame_ms as u64));
        }
        let (spent, secs) = (crate::perf::cpu_ms() - cpu, t.elapsed().as_secs_f64());
        println!("RSS at the end: {:.0} MB", crate::perf::rss_mb());
        println!(
            "round decode in real time: {n} frames, CPU {spent:.0} ms over {secs:.1} s = {:.2}% of one core, {:.2} ms/frame",
            spent / secs / 10.0,
            spent / n as f64
        );
    }

    #[test]
    fn crops_decoder_frames() {
        // Кадр 4×2 в буфере 6×4 (шаг строки 8), видимая область с (2, 2).
        let l = Layout { alloc_h: 4, x: 2, y: 2, w: 4, h: 2 };
        let pitch = 8;
        let mut src = vec![0u8; pitch * 6];
        for row in 0..6 {
            for x in 0..pitch {
                src[row * pitch + x] = (row * 10 + x) as u8;
            }
        }
        let mut out = vec![0u8; 4 * 2 * 3 / 2];
        assert!(crop_nv12(&src, l, &mut out));
        // Y: строки 2–3 с x = 2; UV: строка 4 + 1 = 5 (y/2 = 1) с x = 2.
        assert_eq!(out, [22, 23, 24, 25, 32, 33, 34, 35, 52, 53, 54, 55]);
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
