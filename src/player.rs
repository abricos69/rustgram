//! Видео со звуком: кружки в ленте и видео в просмотрщике.
//!
//! Звук играет плеер голосовых (`audio.rs`): там уже есть вывод, пауза и
//! ускорение без смены тона. У кружка (до минуты) звук AAC Media Foundation
//! декодирует целиком сразу — в 24 кГц моно (ресэмплер Windows): минута —
//! 5,8 МБ и ~20 мс работы. Видео в просмотрщике бывает и часовым, поэтому его
//! звук (48 кГц) декодируется по ходу, на пару секунд вперёд ([`audio::Live`]).
//!
//! Видео декодируется потоком, кадр за кадром, сразу в размер показа, и идёт
//! по часам звука ([`audio::clock`]): кадр уходит в интерфейс, когда звук дошёл
//! до его времени. Поэтому пауза, перемотка и 1.5×/2× у картинки получаются
//! сами, а рассинхронизации неоткуда взяться. Кэша кадров нет.
//!
//! Кадр кружка целиком собирает этот поток ([`Composer`]): уменьшение, круг со
//! сглаженным краем и кольцо прогресса. Интерфейсу остаётся вывести готовую
//! картинку 1:1 — обрезка по кругу и векторная дуга в программном рендере Slint
//! стоили ~1 мс потока интерфейса на каждом кадре.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use slint::{Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::HSTRING;

use crate::audio::{self, Clip, Key, Live};
use crate::tg::{Event, EventSink};
use crate::video::{Hw, Stream};

const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
/// Частота звука кружка: речи хватает полосы до 12 кГц, а WSOLA при ускорении
/// и память (минута — 5,8 МБ) вдвое меньше, чем на 48 кГц.
const RATE: u32 = 24_000;
/// Частота звука видео: там бывает музыка — полная полоса.
const VIDEO_RATE: u32 = 48_000;
/// Сколько звука видео держать готовым впереди.
const AHEAD_MS: u64 = 2_000;
/// Сколько ждать, пока плеер голосовых начнёт звук.
const START_WAIT: Duration = Duration::from_secs(3);

/// Что играть.
#[derive(Clone, Copy)]
pub enum Mode {
    /// Кружок в ленте: круг диаметром до `px` с кольцом прогресса; звук — целиком сразу.
    Round { px: u32 },
    /// Видео в просмотрщике: кадры вписаны в `w`×`h`; звук — по ходу.
    Viewer { w: u32, h: u32 },
}

pub enum Cmd {
    /// Играть с доли `at` (0..1). `dur_ms` — длительность из сообщения (нужна,
    /// если файл её не сообщает или в нём нет звука).
    Play { key: Key, path: PathBuf, at: f32, dur_ms: u32, mode: Mode },
}

/// Плеер видео: отдельный поток `player` (Media Foundation — в своём режиме COM).
pub struct VideoPlayer {
    tx: mpsc::Sender<Cmd>,
}

impl VideoPlayer {
    pub fn new(audio: audio::Player, sink: EventSink) -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new().name("player".into()).spawn(move || run(rx, audio, sink));
        Self { tx }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

fn run(rx: mpsc::Receiver<Cmd>, audio: audio::Player, sink: EventSink) {
    let mf = crate::video::startup();
    let mut hw = Hw::Untried;
    let mut next = None;
    loop {
        let cmd = match next.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        match cmd {
            Cmd::Play { .. } if !mf => sink.send(Event::Error("Видео недоступно: нет Media Foundation".into())),
            Cmd::Play { key, path, at, dur_ms, mode } => {
                next = match play(key, &path, at, dur_ms, mode, &mut hw, &rx, &audio, &sink) {
                    Ok(next) => next,
                    Err(e) => {
                        log::warn!("video {}/{}: {e}", key.0, key.1);
                        let what = if matches!(mode, Mode::Round { .. }) { "видеосообщение" } else { "видео" };
                        sink.send(Event::Error(format!("Не удалось проиграть {what}")));
                        None
                    }
                }
            }
        }
    }
}

/// Играть, пока звук этого сообщения идёт. Возвращает команду, которая
/// прервала проигрывание.
#[allow(clippy::too_many_arguments)]
fn play(
    key: Key,
    path: &Path,
    at: f32,
    dur_ms: u32,
    mode: Mode,
    hw: &mut Hw,
    rx: &mpsc::Receiver<Cmd>,
    audio: &audio::Player,
    sink: &EventSink,
) -> anyhow::Result<Option<Cmd>> {
    let span = crate::perf::Span::new("video.open", key.1 as usize);
    // Звук: у кружка — целиком; у видео — поток, который дописывает этот цикл.
    let (clip, mut sound, mut video) = match mode {
        Mode::Round { .. } => {
            let clip = match AudioStream::open(path, RATE)? {
                Some(mut a) => a.read_all()?,
                None => None,
            };
            let video = Stream::open(path)?;
            (clip.or_else(|| Clip::silence(dur_ms.max(1_000))), None, video)
        }
        Mode::Viewer { w, h } => {
            let video = Stream::open_fit(path, w, h, hw)?;
            let dur = video.duration_ms().filter(|&d| d > 0).unwrap_or(dur_ms.max(1_000));
            let start_ms = (dur as f32 * at.clamp(0.0, 1.0)) as u32;
            match AudioStream::open(path, VIDEO_RATE)? {
                Some(mut a) => {
                    let live = Arc::new(Live::default());
                    live.start_at(start_ms as u64 * a.rate as u64 / 1000);
                    if start_ms > 0 {
                        a.seek(start_ms)?;
                    }
                    a.pump(&live)?;
                    let total = dur as u64 * a.rate as u64 / 1000;
                    (Clip::live(a.rate, total, live.clone()), Some((a, live)), video)
                }
                None => (Clip::silence(dur), None, video),
            }
        }
    };
    let clip = clip.ok_or_else(|| anyhow::anyhow!("пустой звук"))?;
    let dur = clip.duration_ms();
    let mut composer = Composer::default();
    drop(span);
    audio.send(audio::Cmd::PlayClip { key, clip: Arc::new(clip), at });

    let started = Instant::now();
    let cpu = crate::perf::thread_cpu_ms();
    let (mut shown, mut dropped) = (0u32, 0u32);
    let stats = |shown: u32, dropped: u32| {
        if crate::perf::enabled() {
            log::info!(
                target: "rustgram::perf",
                "video.play: {shown} frames shown, {dropped} late, thread CPU {:.0} ms over {:.1} s",
                crate::perf::thread_cpu_ms() - cpu,
                started.elapsed().as_secs_f64()
            );
        }
    };
    // Звук этого сообщения уже шёл (его конец или смена сообщения — конец и видео).
    let mut seen = false;
    let mut seq = None;
    let mut pending: Option<crate::video::Frame> = None;
    // Показать ближайший кадр сразу, даже на паузе (старт, перемотка).
    let mut need = true;
    let mut eos = false;
    loop {
        match rx.try_recv() {
            Ok(cmd) => {
                stats(shown, dropped);
                return Ok(Some(cmd));
            }
            Err(TryRecvError::Disconnected) => return Ok(None),
            Err(TryRecvError::Empty) => {}
        }
        // Звук видео — на пару секунд вперёд (и перемотка, если звук её заказал).
        if let Some((a, live)) = sound.as_mut() {
            a.pump(live)?;
        }
        let now = audio::clock();
        if now.key != Some(key) {
            if seen || started.elapsed() > START_WAIT {
                stats(shown, dropped);
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        seen = true;
        if seq != Some(now.seq) {
            // Старт или перемотка звука: картинка — следом. В начале файла
            // перематывать нечего.
            if seq.is_some() || now.ms > video.frame_ms {
                video.seek(now.ms)?;
                pending = None;
                eos = false;
            }
            seq = Some(now.seq);
            need = true;
        }
        if pending.is_none() && !eos {
            match video.read()? {
                Some(f) => pending = Some(f),
                None => eos = true,
            }
        }
        let Some(pts) = pending.as_ref().map(|f| f.pts_ms) else {
            // Видео кончилось раньше звука: последний кадр остаётся на экране.
            std::thread::sleep(Duration::from_millis(40));
            continue;
        };
        let due = pts <= now.ms + 4;
        // Кадр до точки перемотки (от ключевого кадра) — только декодировать.
        if due && need && pts + video.frame_ms < now.ms {
            pending = None;
            continue;
        }
        if due || need {
            let f = pending.take().expect("кадр есть");
            // Опоздавший кадр (процессор был занят) не показываем — сразу следующий.
            let late = pts + 2 * video.frame_ms < now.ms;
            if need || !late {
                let bt709 = video.bt709;
                if let Some((nv12, w, h)) = video.nv12(&f) {
                    let (chat, id) = key;
                    match mode {
                        Mode::Round { px } => {
                            let progress = now.ms as f32 / dur.max(1) as f32;
                            let buf = composer.frame(nv12, w, h, bt709, px, Some(progress));
                            sink.send(Event::RoundFrame { chat, id, buf });
                        }
                        Mode::Viewer { .. } => {
                            let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
                            crate::anim::nv12_to_rgb(nv12, w as usize, h as usize, bt709, buf.make_mut_bytes());
                            sink.send(Event::ViewerFrame { chat, id, buf, pos_ms: now.ms, dur_ms: dur });
                        }
                    }
                    shown += 1;
                }
                need = false;
            } else {
                dropped += 1;
            }
            continue;
        }
        // Ждём времени кадра (на паузе часы стоят — проверяем изредка).
        let wait = if now.playing { (pts - now.ms).clamp(1, 30) } else { 40 };
        std::thread::sleep(Duration::from_millis(wait as u64));
    }
}

// ═══════════════════════════ звук ═══════════════════════════

/// Звуковая дорожка файла: Media Foundation декодирует AAC и сразу приводит к
/// моно `rate` (ресэмплер Windows; если недоступен — исходная частота).
struct AudioStream {
    reader: IMFSourceReader,
    rate: u32,
    ch: usize,
    eos: bool,
}

impl AudioStream {
    /// `None` — звуковой дорожки нет.
    fn open(path: &Path, rate: u32) -> anyhow::Result<Option<AudioStream>> {
        // SAFETY: вызовы Media Foundation с корректными аргументами.
        unsafe {
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            if reader.SetStreamSelection(AUDIO, true).is_err() {
                return Ok(None);
            }
            let float = |rate: Option<u32>| -> windows::core::Result<()> {
                let mt = MFCreateMediaType()?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
                if let Some(rate) = rate {
                    mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
                    mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                    mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
                    mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                    mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * 4)?;
                }
                reader.SetCurrentMediaType(AUDIO, None, &mt)
            };
            // Частоту и каналы приводит ресэмплер Windows; не вышло — исходный формат.
            if float(Some(rate)).is_err() {
                float(None)?;
            }
            let cur = reader.GetCurrentMediaType(AUDIO)?;
            let ch = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize;
            let rate = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
            Ok(Some(AudioStream { reader, rate, ch, eos: false }))
        }
    }

    /// Следующая порция: с какого отсчёта она начинается и сам звук (моно).
    fn read(&mut self, out: &mut Vec<f32>) -> anyhow::Result<Option<u64>> {
        // SAFETY: вызовы Media Foundation; буфер читается только между Lock и Unlock.
        unsafe {
            loop {
                let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
                self.reader.ReadSample(AUDIO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    self.eos = true;
                    return Ok(None);
                }
                let Some(sample) = sample else { continue };
                let buf = sample.ConvertToContiguousBuffer()?;
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let data = std::slice::from_raw_parts(p as *const f32, len as usize / 4);
                out.clear();
                if self.ch == 1 {
                    out.extend_from_slice(data);
                } else {
                    out.extend(data.chunks_exact(self.ch).map(|f| f.iter().sum::<f32>() / self.ch as f32));
                }
                buf.Unlock()?;
                // Время — в единицах по 100 нс.
                return Ok(Some(ts.max(0) as u64 * self.rate as u64 / 10_000_000));
            }
        }
    }

    /// Весь звук (кружок).
    fn read_all(&mut self) -> anyhow::Result<Option<Clip>> {
        let _span = crate::perf::Span::new("round.audio", 0);
        let (mut pcm, mut part) = (Vec::new(), Vec::new());
        while self.read(&mut part)?.is_some() {
            pcm.extend_from_slice(&part);
        }
        Ok(Clip::from_pcm(self.rate, pcm))
    }

    fn seek(&mut self, ms: u32) -> anyhow::Result<()> {
        crate::video::seek_reader(&self.reader, ms)?;
        self.eos = false;
        Ok(())
    }

    /// Дописать звук видео на [`AHEAD_MS`] вперёд; заявка на перемотку — сначала.
    fn pump(&mut self, live: &Live) -> anyhow::Result<()> {
        if let Some(at) = live.take_seek() {
            self.seek((at * 1000 / self.rate as u64) as u32)?;
        }
        let ahead = (AHEAD_MS * self.rate as u64 / 1000) as usize;
        let mut part = Vec::new();
        while !self.eos && live.ahead() < ahead {
            match self.read(&mut part)? {
                Some(at) => live.push(at, &part),
                None => live.finish(),
            }
        }
        Ok(())
    }
}

// ═══════════════════════════ кадр ═══════════════════════════

/// Сборка кадра кружка; буферы и таблицы переиспользуются от кадра к кадру.
#[derive(Default)]
pub struct Composer {
    /// Уменьшенный NV12 и он же в RGB.
    small: Vec<u8>,
    rgb: Vec<u8>,
    /// Таблицы билинейного уменьшения: (исходный размер, итоговый) → (индекс, доля).
    tabs: Option<((u32, u32), Vec<(u32, u32)>, Vec<(u32, u32)>)>,
}

impl Composer {
    /// Видимая область NV12 (`w`×`h`) → круг диаметром `px` (не больше исходного
    /// квадрата): RGBA с премультипликацией, углы прозрачные, край сглажен.
    /// `progress` (0..1) — кольцо по краю.
    pub fn frame(
        &mut self,
        nv12: &[u8],
        w: u32,
        h: u32,
        bt709: bool,
        px: u32,
        progress: Option<f32>,
    ) -> SharedPixelBuffer<Rgba8Pixel> {
        // Квадрат по центру (кружки и так квадратные) и диаметр — чётные.
        let s = w.min(h) & !1;
        let (ox, oy) = (((w - s) / 2) & !1, ((h - s) / 2) & !1);
        let d = (px.min(s) & !1).max(2);
        self.scale(nv12, w, h, ox, oy, s, d);
        let n = d as usize;
        self.rgb.resize(n * n * 3, 0);
        crate::anim::nv12_to_rgb(&self.small, n, n, bt709, &mut self.rgb);
        let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(d, d);
        circle(&self.rgb, d, progress, out.make_mut_slice());
        out
    }

    /// Квадрат `s`×`s` с (`ox`, `oy`) → `d`×`d` в `small` (NV12). Уменьшение —
    /// билинейное (2×2 отсчёта, ~0,1 мс): кружок уменьшается не больше чем
    /// вдвое, а видео с камеры и так мягкое.
    #[allow(clippy::too_many_arguments)]
    fn scale(&mut self, src: &[u8], w: u32, h: u32, ox: u32, oy: u32, s: u32, d: u32) {
        let (w, h, ox, oy, n) = (w as usize, h as usize, ox as usize, oy as usize, d as usize);
        self.small.resize(n * n * 3 / 2, 0);
        let (luma, chroma) = src.split_at(w * h);
        let (dst_y, dst_uv) = self.small.split_at_mut(n * n);
        if s == d {
            for r in 0..n {
                dst_y[r * n..][..n].copy_from_slice(&luma[(oy + r) * w + ox..][..n]);
            }
            for r in 0..n / 2 {
                dst_uv[r * n..][..n].copy_from_slice(&chroma[(oy / 2 + r) * w + ox..][..n]);
            }
            return;
        }
        if self.tabs.as_ref().is_none_or(|t| t.0 != (s, d)) {
            self.tabs = Some(((s, d), taps(s, d), taps(s / 2, d / 2)));
        }
        let (_, full, half) = self.tabs.as_ref().expect("таблицы есть");
        let mix = |a: u8, b: u8, c: u8, e: u8, fx: u32, fy: u32| {
            let top = a as u32 * (256 - fx) + b as u32 * fx;
            let bot = c as u32 * (256 - fx) + e as u32 * fx;
            ((top * (256 - fy) + bot * fy + 32_768) >> 16) as u8
        };
        for (r, &(y0, fy)) in full.iter().enumerate() {
            let r0 = &luma[(oy + y0 as usize) * w + ox..];
            let r1 = &luma[(oy + y0 as usize + 1) * w + ox..];
            for (o, &(x0, fx)) in dst_y[r * n..][..n].iter_mut().zip(full) {
                let x = x0 as usize;
                *o = mix(r0[x], r0[x + 1], r1[x], r1[x + 1], fx, fy);
            }
        }
        // UV — пары байт, строки той же ширины `w`.
        for (r, &(y0, fy)) in half.iter().enumerate() {
            let r0 = &chroma[(oy / 2 + y0 as usize) * w + ox..];
            let r1 = &chroma[(oy / 2 + y0 as usize + 1) * w + ox..];
            for (o, &(x0, fx)) in dst_uv[r * n..][..n].chunks_exact_mut(2).zip(half) {
                let x = x0 as usize * 2;
                o[0] = mix(r0[x], r0[x + 2], r1[x], r1[x + 2], fx, fy);
                o[1] = mix(r0[x + 1], r0[x + 3], r1[x + 1], r1[x + 3], fx, fy);
            }
        }
    }
}

/// Отсчёты билинейного уменьшения `from` → `to`: левый индекс и доля правого (0..256).
fn taps(from: u32, to: u32) -> Vec<(u32, u32)> {
    (0..to)
        .map(|i| {
            // Центр выходного пикселя в координатах источника, в 1/256.
            let pos = ((2 * i + 1) as u64 * from as u64 * 128 / to as u64).saturating_sub(128) as u32;
            let (x0, f) = (pos >> 8, pos & 255);
            if x0 + 1 >= from { (from.saturating_sub(2), 256) } else { (x0, f) }
        })
        .collect()
}

/// RGB `d`×`d` → круг (RGBA с премультипликацией) с кольцом прогресса.
fn circle(rgb: &[u8], d: u32, progress: Option<f32>, out: &mut [Rgba8Pixel]) {
    let n = d as usize;
    let r = d as f32 / 2.0;
    // Кольцо: толщина ~1/80 диаметра (3 px при 240), чуть внутри края.
    let t = (d as f32 / 80.0).max(2.0);
    let ring = r - t / 2.0 - d as f32 / 120.0;
    let sweep = progress.map(|p| p.clamp(0.0, 1.0) * std::f32::consts::TAU);
    // Внутри этого радиуса — ни края, ни кольца: пиксель просто копируется.
    let inner = if sweep.is_some() { ring - t / 2.0 - 1.0 } else { r - 1.0 };
    for y in 0..n {
        let dy = y as f32 + 0.5 - r;
        let half = (inner * inner - dy * dy).max(0.0).sqrt();
        for x in 0..n {
            let i = y * n + x;
            let (cr, cg, cb) = (rgb[i * 3], rgb[i * 3 + 1], rgb[i * 3 + 2]);
            let dx = x as f32 + 0.5 - r;
            if dx.abs() < half {
                out[i] = Rgba8Pixel { r: cr, g: cg, b: cb, a: 255 };
                continue;
            }
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r - dist + 0.5).clamp(0.0, 1.0);
            if cov == 0.0 {
                out[i] = Rgba8Pixel { r: 0, g: 0, b: 0, a: 0 };
                continue;
            }
            let (mut fr, mut fg, mut fb) = (cr as f32, cg as f32, cb as f32);
            if let Some(sweep) = sweep {
                // Угол от верха по часовой стрелке.
                let mut a = dx.atan2(-dy);
                if a < 0.0 {
                    a += std::f32::consts::TAU;
                }
                let k = (t / 2.0 - (dist - ring).abs() + 0.5).clamp(0.0, 1.0) * 0.85;
                if k > 0.0 && a <= sweep {
                    fr += (255.0 - fr) * k;
                    fg += (255.0 - fg) * k;
                    fb += (255.0 - fb) * k;
                }
            }
            out[i] = Rgba8Pixel {
                r: (fr * cov + 0.5) as u8,
                g: (fg * cov + 0.5) as u8,
                b: (fb * cov + 0.5) as u8,
                a: (255.0 * cov + 0.5) as u8,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taps_stay_inside_the_source() {
        for (from, to) in [(384, 240), (384, 300), (400, 240), (192, 120), (10, 9)] {
            let t = taps(from, to);
            assert_eq!(t.len(), to as usize);
            assert!(t.iter().all(|&(x, f)| x + 1 < from && f <= 256), "{from}->{to}");
        }
        // Середина источника — середина результата.
        assert_eq!(taps(4, 2), vec![(0, 128), (2, 128)]);
    }

    #[test]
    fn composes_a_round_frame() {
        // Серый квадрат 64×64 (Y = 126, UV = 128) → круг 48 px с кольцом на четверти.
        let (w, h) = (64u32, 64u32);
        let mut nv12 = vec![126u8; (w * h) as usize];
        nv12.extend(std::iter::repeat_n(128u8, (w * h / 2) as usize));
        let t = std::time::Instant::now();
        let img = Composer::default().frame(&nv12, w, h, false, 48, Some(0.25));
        println!("compose 64->48: {:?}", t.elapsed());
        assert_eq!((img.width(), img.height()), (48, 48));
        let px = |x: usize, y: usize| img.as_slice()[y * 48 + x];
        assert_eq!(px(0, 0).a, 0, "угол прозрачный");
        assert_eq!(px(24, 24).a, 255, "центр непрозрачный");
        let gray = px(24, 24).r;
        // Кольцо: справа сверху (до четверти) светлее середины, слева — нет.
        assert!(px(46, 23).r > gray + 40, "кольцо на 3 часах: {:?}", px(46, 23));
        assert!(px(1, 23).r <= gray + 2, "слева кольца нет: {:?}", px(1, 23));
    }

    #[test]
    fn decodes_demo_round_audio() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/demo-round.mp4");
        assert!(crate::video::startup());
        let t = std::time::Instant::now();
        let clip = AudioStream::open(&path, RATE).unwrap().expect("звук есть").read_all().unwrap().expect("звук");
        let took = t.elapsed();
        // ffprobe: 11.34 с.
        assert!((clip.duration_ms() as i64 - 11_340).abs() < 120, "{}", clip.duration_ms());
        let pcm = clip.decode_all();
        // Ресэмплер Windows отдал 24 кГц моно.
        let rate = pcm.len() as f64 * 1000.0 / clip.duration_ms() as f64;
        assert!((rate / RATE as f64 - 1.0).abs() < 0.01, "частота {rate}");
        let peak = pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.1, "peak {peak}");
        println!("round audio: {} ms decoded in {took:?}, {} samples", clip.duration_ms(), pcm.len());
    }
}
