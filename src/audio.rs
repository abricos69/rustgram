//! Голосовые сообщения: OGG → Opus (`opus1`) → WSOLA (`wsola`, ускорение
//! без смены тона) → WASAPI (`cpal`). Всё на чистом Rust.
//!
//! Файл голосового (десятки КБ) разбирается на пакеты Opus в памяти, а звук
//! декодируется прямо в звуковом колбэке порциями по 20–60 мс: распакованный
//! звук целиком нигде не хранится, перемотка — переход к нужному пакету.
//!
//! Звук декодируется в частоте своей полосы (16 или 24 кГц, см. [`band_rate`]),
//! а к частоте устройства его приводит ресэмплер Windows. Так WSOLA при
//! ускорении стоит в 4–7 раз меньше, чем на 48 кГц, а звук тот же.
//! Звуковое устройство открыто, только пока что-то играет (и несколько секунд
//! после паузы — чтобы продолжение было мгновенным).
//!
//! Тот же плеер играет звук кружков (готовый PCM от `round.rs`), а видео
//! кружка идёт по часам [`clock`]: пауза, перемотка и ускорение у картинки
//! те же, что у звука.

use std::collections::VecDeque;
use std::num::{NonZeroU16, NonZeroU32};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::tg::{Event, EventSink};

/// Частота, в которой считаются гранулы Ogg Opus.
const OPUS_RATE: u32 = 48_000;
/// Сколько декодировать до точки перемотки, чтобы декодер «вошёл» в звук (80 мс по RFC 7845).
const PRE_ROLL_MS: u64 = 80;
/// Сколько держать устройство открытым после паузы или конца записи.
const IDLE_CLOSE: Duration = Duration::from_secs(5);
/// Как часто проверять позицию. Интерфейсу она уходит, только когда на экране
/// что-то меняется (столбик волны или секунда): каждый кадр программного рендера
/// стоит ~1 мс, а 10 перерисовок в секунду — больше процента ядра.
const TICK: Duration = Duration::from_millis(100);
/// Столбиков в волне голосового в ленте.
pub const WAVE_BARS: u32 = 40;

// ═══════════════════════════ OGG Opus ═══════════════════════════

/// Звук для проигрывания: пакеты OGG Opus (голосовые), готовый PCM (кружки),
/// звук, который декодируется по ходу (видео), или тишина (видео без звука).
/// Все позиции — в отсчётах частоты декодирования `rate` от начала звука.
pub struct Clip {
    rate: u32,
    /// Длительность в отсчётах (без pre-skip).
    total: u64,
    data: Data,
}

enum Data {
    Opus {
        packets: Vec<Vec<u8>>,
        starts: Vec<u64>,
        /// Отсчёты в начале потока, которые нужно выбросить (`pre-skip` из OpusHead).
        pre_skip: u64,
    },
    /// Моно PCM (кружок: звук из MP4 декодирует Media Foundation).
    Pcm(Vec<f32>),
    /// Звук видео: декодируется по ходу проигрывания (см. [`Live`]).
    Live(Arc<Live>),
    /// Тишина: у видео нет звуковой дорожки, а часы для картинки нужны.
    Silence,
}

/// Звук, который по ходу проигрывания декодирует поток плеера (видео в
/// просмотрщике — до часа и больше, целиком его не держим): он дописывает
/// отсчёты на пару секунд вперёд, звуковой колбэк забирает. Перемотка —
/// заявка, которую поток плеера выполняет.
#[derive(Default)]
pub struct Live {
    q: Mutex<LiveQ>,
}

#[derive(Default)]
struct LiveQ {
    /// Отсчёт клипа, с которого начинается `buf`.
    start: u64,
    buf: VecDeque<f32>,
    /// Поток плеера дошёл до конца звука.
    eof: bool,
    /// Заявка на перемотку (отсчёт клипа).
    seek: Option<u64>,
}

impl Live {
    fn lock(&self) -> std::sync::MutexGuard<'_, LiveQ> {
        self.q.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Начать с отсчёта `at` (до первого `push`).
    pub fn start_at(&self, at: u64) {
        let mut q = self.lock();
        q.start = at;
        q.buf.clear();
    }

    /// Сколько отсчётов готово впереди.
    pub fn ahead(&self) -> usize {
        self.lock().buf.len()
    }

    /// Забрать заявку на перемотку: с какого отсчёта писать дальше.
    pub fn take_seek(&self) -> Option<u64> {
        self.lock().seek.take()
    }

    /// Дописать отсчёты, начиная с отсчёта `at` клипа: то, что раньше нужного
    /// места, отбрасывается (декодер встаёт на кадр до точки перемотки), разрыв
    /// заполняется тишиной.
    pub fn push(&self, at: u64, pcm: &[f32]) {
        let mut q = self.lock();
        if q.seek.is_some() {
            return;
        }
        let end = q.start + q.buf.len() as u64;
        if at > end {
            let gap = (at - end).min(48_000) as usize;
            q.buf.extend(std::iter::repeat_n(0.0, gap));
        }
        let skip = (end.saturating_sub(at) as usize).min(pcm.len());
        q.buf.extend(pcm[skip..].iter().copied());
    }

    /// Звук кончился.
    pub fn finish(&self) {
        self.lock().eof = true;
    }

    /// Перемотка со стороны проигрывания: буфер — мимо, поток плеера перематывает.
    fn seek(&self, at: u64) {
        let mut q = self.lock();
        if q.start == at && !q.buf.is_empty() {
            return;
        }
        q.start = at;
        q.buf.clear();
        q.eof = false;
        q.seek = Some(at);
    }
}

/// Что дал источник: звук, пока ничего (видео ещё не декодировало), конец.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Next {
    Data,
    Wait,
    End,
}

impl Clip {
    pub fn parse(data: &[u8]) -> Option<Clip> {
        let mut rd = ogg::reading::PacketReader::new(std::io::Cursor::new(data));
        let head = rd.read_packet().ok()??;
        let h = &head.data;
        // OpusHead: каналы — байт 9, pre-skip — 10..12, семейство раскладки — 18.
        // Голосовые Telegram — всегда моно/стерео без многопоточной раскладки.
        if !h.starts_with(b"OpusHead") || h.len() < 19 || h[18] != 0 || !(1..=2).contains(&h[9]) {
            return None;
        }
        let pre_skip = u16::from_le_bytes([h[10], h[11]]) as u64;
        let tags = rd.read_packet().ok()??;
        if !tags.data.starts_with(b"OpusTags") {
            return None;
        }
        let (mut packets, mut starts, mut pos, mut end_gp, mut rate) = (Vec::new(), Vec::new(), 0u64, None, 16_000);
        while let Ok(Some(p)) = rd.read_packet() {
            let Some(n) = packet_samples(&p.data) else { continue };
            if p.last_in_stream() {
                end_gp = Some(p.absgp_page());
            }
            rate = rate.max(band_rate(p.data[0]));
            starts.push(pos);
            pos += n as u64;
            packets.push(p.data);
        }
        // Конец — по грануле последней страницы (она учитывает обрезку хвоста).
        let end = end_gp.filter(|&g| g > pre_skip && g <= pos).unwrap_or(pos);
        // Гранулы — в отсчётах 48 кГц; длительности пакетов делятся на 2 и 3 нацело.
        let k = (OPUS_RATE / rate) as u64;
        let total = end.saturating_sub(pre_skip) / k;
        starts.iter_mut().for_each(|s| *s /= k);
        let data = Data::Opus { packets, starts, pre_skip: pre_skip / k };
        (total > 0).then_some(Clip { rate, total, data })
    }

    /// Готовый моно PCM в частоте `rate`.
    pub fn from_pcm(rate: u32, pcm: Vec<f32>) -> Option<Clip> {
        (rate > 0 && !pcm.is_empty()).then(|| Clip { rate, total: pcm.len() as u64, data: Data::Pcm(pcm) })
    }

    /// Звук видео, который декодируется по ходу: `total` — длительность в отсчётах `rate`.
    pub fn live(rate: u32, total: u64, live: Arc<Live>) -> Option<Clip> {
        (rate > 0 && total > 0).then(|| Clip { rate, total, data: Data::Live(live) })
    }

    /// Тишина длительностью `ms`.
    pub fn silence(ms: u32) -> Option<Clip> {
        (ms > 0).then(|| Clip { rate: 8_000, total: ms as u64 * 8, data: Data::Silence })
    }

    pub fn duration_ms(&self) -> u32 {
        (self.total * 1000 / self.rate as u64) as u32
    }

    /// Весь звук (моно, в частоте декодирования `rate`) — для волны и тестов; при проигрывании не нужен.
    pub fn decode_all(&self) -> Vec<f32> {
        let Ok(mut src) = Source::new(self, 0) else { return Vec::new() };
        let mut out = Vec::with_capacity(self.total as usize);
        while src.decode_next(self, |s| out.extend_from_slice(s)) == Next::Data {}
        out
    }
}

/// Частота, которой хватает для полосы пакета (байт TOC, RFC 6716, 3.1):
/// узкая/средняя/широкая полоса (до 8 кГц звука) — 16 кГц, сверхширокая и полная — 24 кГц.
/// В речи выше 12 кГц почти нет звука, а WSOLA на 48 кГц стоит в 4 раза дороже.
fn band_rate(toc: u8) -> u32 {
    match toc >> 3 {
        0..=11 | 16..=23 => 16_000,
        _ => 24_000,
    }
}

/// Отсчётов (48 кГц) в пакете Opus — по байту TOC (RFC 6716, 3.1).
fn packet_samples(p: &[u8]) -> Option<usize> {
    let toc = *p.first()?;
    let config = toc >> 3;
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][(config & 3) as usize], // SILK: 10/20/40/60 мс
        12..=15 => [480, 960][(config & 1) as usize],            // Hybrid: 10/20 мс
        _ => [120, 240, 480, 960][(config & 3) as usize],         // CELT: 2,5/5/10/20 мс
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => (*p.get(1)? & 0x3f) as usize,
    };
    let n = frame * frames;
    (n > 0 && n <= 5_760).then_some(n)
}

/// Позиция в клипе (и декодер, если клип — Opus).
struct Source {
    /// Сколько отсчётов клипа уже выдано.
    pos: u64,
    opus: Option<OpusState>,
    /// Порция звука из [`Live`] (без выделения памяти в звуковом колбэке).
    chunk: Vec<f32>,
}

struct OpusState {
    dec: opus1::OpusDecoder,
    next: usize,
    /// Сколько отсчётов выбросить из следующих декодированных (pre-skip, перемотка).
    skip: u64,
    pcm: Vec<f32>,
}

/// Порция готового PCM за один вызов (20 мс при 48 кГц).
const PCM_CHUNK: u64 = 960;

impl Source {
    /// Источник, готовый выдавать звук с отсчёта `at` (без pre-skip).
    fn new(clip: &Clip, at: u64) -> Result<Self, opus1::Error> {
        let at = at.min(clip.total);
        let chunk = Vec::new();
        let (starts, pre_skip) = match &clip.data {
            Data::Opus { starts, pre_skip, .. } => (starts, pre_skip),
            Data::Live(live) => {
                live.seek(at);
                return Ok(Self { pos: at, opus: None, chunk: Vec::with_capacity(PCM_CHUNK as usize) });
            }
            _ => return Ok(Self { pos: at, opus: None, chunk }),
        };
        let target = at + pre_skip;
        let from = target.saturating_sub(clip.rate as u64 * PRE_ROLL_MS / 1000);
        let next = starts.partition_point(|&s| s <= from).saturating_sub(1);
        let start = starts.get(next).copied().unwrap_or(0);
        let rate = if clip.rate == 24_000 { opus1::SampleRate::Hz24000 } else { opus1::SampleRate::Hz16000 };
        let opus = OpusState {
            dec: opus1::OpusDecoder::new(rate, opus1::Channels::Mono)?,
            next,
            skip: target - start.min(target),
            pcm: vec![0.0; 5_760],
        };
        Ok(Self { pos: at, opus: Some(opus), chunk })
    }

    /// Выдать в `out` следующую порцию звука.
    fn decode_next(&mut self, clip: &Clip, mut out: impl FnMut(&[f32])) -> Next {
        if self.pos >= clip.total {
            return Next::End;
        }
        let (packets, o) = match (&clip.data, &mut self.opus) {
            (Data::Pcm(pcm), _) => {
                let end = (self.pos + PCM_CHUNK).min(clip.total);
                out(&pcm[self.pos as usize..end as usize]);
                self.pos = end;
                return Next::Data;
            }
            (Data::Silence, _) => {
                static ZEROS: [f32; PCM_CHUNK as usize] = [0.0; PCM_CHUNK as usize];
                let n = PCM_CHUNK.min(clip.total - self.pos);
                out(&ZEROS[..n as usize]);
                self.pos += n;
                return Next::Data;
            }
            (Data::Live(live), _) => {
                let mut q = live.lock();
                if q.seek.is_some() || q.start != self.pos || q.buf.is_empty() {
                    let done = q.eof && q.seek.is_none() && q.buf.is_empty() && q.start == self.pos;
                    return if done { Next::End } else { Next::Wait };
                }
                let n = q.buf.len().min(PCM_CHUNK as usize).min((clip.total - self.pos) as usize);
                self.chunk.clear();
                self.chunk.extend(q.buf.drain(..n));
                q.start += n as u64;
                drop(q);
                self.pos += n as u64;
                out(&self.chunk);
                return Next::Data;
            }
            (Data::Opus { packets, .. }, Some(o)) => (packets, o),
            (Data::Opus { .. }, None) => return Next::End,
        };
        let Some(p) = packets.get(o.next) else {
            self.pos = clip.total;
            return Next::End;
        };
        o.next += 1;
        // Битый пакет — маскировка его длины (как при потере пакета).
        let cap = o.pcm.len();
        let n = match o.dec.decode(p, cap, &mut o.pcm) {
            Ok(n) => n,
            Err(_) => {
                let lost = packet_samples(p).unwrap_or(960) * clip.rate as usize / OPUS_RATE as usize;
                o.dec.decode(&[], lost, &mut o.pcm).unwrap_or(0)
            }
        };
        let drop = (o.skip.min(n as u64)) as usize;
        o.skip -= drop as u64;
        let keep = ((n - drop) as u64).min(clip.total - self.pos) as usize;
        self.pos += keep as u64;
        if keep > 0 {
            out(&o.pcm[drop..drop + keep]);
        }
        Next::Data
    }
}

// ═══════════════════════════ проигрывание ═══════════════════════════

/// Состояние проигрывания (живёт под мьютексом, его читает звуковой колбэк).
struct Playback {
    clip: Arc<Clip>,
    src: Source,
    ts: wsola::TimeStretch,
    tempo: f32,
    /// Готовый к выводу звук (моно, частота клипа, уже с учётом скорости).
    ready: VecDeque<f32>,
    hop: Vec<f32>,
    /// Позиция того, что уже отдано устройству, в отсчётах клипа.
    played: f64,
    /// Шаг по `ready` на один отсчёт потока (≠ 1, если WASAPI не принял частоту клипа).
    step: f64,
    frac: f64,
    prev: f32,
    cur: f32,
    /// Источник кончился (у видео звук может кончиться раньше длительности).
    done: bool,
}

impl Playback {
    fn new(clip: Arc<Clip>, at: u64, tempo: f32, step: f64) -> Option<Self> {
        let src = Source::new(&clip, at).ok()?;
        let mut ts = wsola::TimeStretch::new(NonZeroU32::new(clip.rate)?, NonZeroU16::new(1)?).ok()?;
        ts.set_tempo(tempo);
        let hop = vec![0.0; ts.min_output_buff_size() * 8];
        let ready = VecDeque::with_capacity(8_192);
        Some(Self { clip, src, ts, tempo, ready, hop, played: at as f64, step, frac: 0.0, prev: 0.0, cur: 0.0, done: false })
    }

    fn stretching(&self) -> bool {
        (self.tempo - 1.0).abs() > 0.01
    }

    /// Дополнить `ready` следующей порцией. При конце звука хвост WSOLA
    /// к этому моменту уже выдан в `ready`.
    fn produce(&mut self) -> Next {
        let stretching = self.stretching();
        let (ts, ready) = (&mut self.ts, &mut self.ready);
        let next = self.src.decode_next(&self.clip, |s| {
            if stretching {
                ts.push(s);
            } else {
                ready.extend(s.iter().copied());
            }
        });
        if next == Next::End {
            self.done = true;
        }
        if stretching && next != Next::Wait {
            if next == Next::End {
                self.ts.set_draining();
            }
            self.pull_stretched();
        }
        next
    }

    fn pull_stretched(&mut self) {
        while let Ok(n) = self.ts.pull(&mut self.hop) {
            self.ready.extend(self.hop[..n].iter().copied());
        }
    }

    fn set_tempo(&mut self, tempo: f32) {
        if self.stretching() && (tempo - 1.0).abs() <= 0.01 {
            // Без ускорения WSOLA не нужен: выдаём накопленное в нём и выключаем.
            self.ts.set_draining();
            self.pull_stretched();
            self.ts.reset();
        }
        self.tempo = tempo;
        self.ts.set_tempo(tempo);
    }

    /// Позиция того, что сейчас звучит, в отсчётах клипа. Считается по выданному
    /// звуку: каждый его отсчёт при ускорении — это `tempo` отсчётов клипа
    /// (буфер WSOLA хранит и уже обработанный звук, по нему позицию не узнать).
    fn position(&self) -> u64 {
        self.played.min(self.clip.total as f64) as u64
    }

    fn position_ms(&self) -> u32 {
        (self.position() * 1000 / self.clip.rate as u64) as u32
    }

    fn pop(&mut self) -> f32 {
        match self.ready.pop_front() {
            Some(s) => {
                self.played += if self.stretching() { self.tempo as f64 } else { 1.0 };
                s
            }
            None => 0.0,
        }
    }

    /// Заполнить буфер устройства (`ch` каналов). `false` — звук кончился.
    fn fill(&mut self, out: &mut [f32], ch: usize, volume: f32) -> bool {
        let frames = out.len() / ch.max(1);
        let need = (frames as f64 * self.step).ceil() as usize + 2;
        // Звук видео ещё не декодирован — тишина, часы стоят (картинка ждёт).
        while self.ready.len() < need && self.produce() == Next::Data {}
        let resample = (self.step - 1.0).abs() > 1e-9;
        for frame in out.chunks_mut(ch.max(1)) {
            let s = if resample {
                // Линейная интерполяция — запасной путь, если WASAPI не принял частоту клипа.
                self.frac += self.step;
                while self.frac >= 1.0 {
                    self.prev = self.cur;
                    self.cur = self.pop();
                    self.frac -= 1.0;
                }
                self.prev + (self.cur - self.prev) * self.frac as f32
            } else {
                self.pop()
            };
            frame.fill(s * volume);
        }
        let finished = self.done || self.src.pos >= self.clip.total;
        !finished || !self.ready.is_empty()
    }
}

struct Shared {
    pb: Mutex<Option<Playback>>,
    paused: AtomicBool,
    ended: AtomicBool,
    /// Громкость (биты f32).
    volume: AtomicU32,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Playback>> {
        self.pb.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Открытый вывод звука.
struct Out {
    stream: cpal::Stream,
    /// Частота, в которой ему отдаётся звук.
    rate: u32,
    /// Шаг пересчёта частоты (1 — пересчитывает Windows).
    step: f64,
}

/// Открыть вывод звука для частоты `rate`.
fn open_stream(shared: Arc<Shared>, rate: u32) -> anyhow::Result<Out> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let dev = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("нет устройства вывода звука"))?;
    let def = dev.default_output_config()?;
    let ch = def.channels() as usize;
    let build = |rate: u32| {
        let shared = shared.clone();
        let cfg = cpal::StreamConfig { channels: def.channels(), sample_rate: rate, buffer_size: cpal::BufferSize::Default };
        dev.build_output_stream::<f32, _, _>(
            cfg,
            move |out: &mut [f32], info: &cpal::OutputCallbackInfo| {
                // Звуковой поток не ждёт: если состояние сейчас меняется — тишина на один буфер.
                let ok = !shared.paused.load(Ordering::Relaxed)
                    && match shared.pb.try_lock().as_deref_mut() {
                        Ok(Some(pb)) => {
                            // Часы — то, что звучит сейчас: начало этого буфера минус
                            // задержка вывода (буфер уходит в динамики не сразу).
                            let ts = info.timestamp();
                            let lat = ts.playback.duration_since(ts.callback);
                            let lat_ms = (lat.as_secs_f32() * 1000.0 * pb.tempo.max(1.0)) as u32;
                            CLOCK.ms.store(pb.position_ms().saturating_sub(lat_ms), Ordering::Relaxed);
                            let volume = f32::from_bits(shared.volume.load(Ordering::Relaxed));
                            if !pb.fill(out, ch, volume) {
                                shared.ended.store(true, Ordering::Relaxed);
                            }
                            true
                        }
                        _ => false,
                    };
                if !ok {
                    out.fill(0.0);
                }
            },
            |e| log::warn!("audio: {e}"),
            None,
        )
    };
    // Частоту клипа WASAPI сам приводит к частоте устройства (AUTOCONVERTPCM,
    // ресэмплер Windows в хорошем качестве — SRC_DEFAULT_QUALITY).
    let (stream, step) = match build(rate) {
        Ok(s) => (s, 1.0),
        Err(e) => {
            log::info!("audio: {rate} Гц не принято ({e}), частота устройства {}", def.sample_rate());
            (build(def.sample_rate())?, rate as f64 / def.sample_rate() as f64)
        }
    };
    stream.play()?;
    Ok(Out { stream, rate, step })
}

// ═══════════════════════════ плеер ═══════════════════════════

/// Какое сообщение играет.
pub type Key = (i64, i32);

/// Часы проигрывания: что играет и сколько мс его звука уже прозвучало.
/// По ним идёт видео кружка (`round.rs`).
struct Clock {
    key: Mutex<Option<Key>>,
    ms: AtomicU32,
    /// Растёт при каждом старте и перемотке: видео перематывается следом.
    seq: AtomicU32,
    playing: AtomicBool,
}

static CLOCK: Clock =
    Clock { key: Mutex::new(None), ms: AtomicU32::new(0), seq: AtomicU32::new(0), playing: AtomicBool::new(false) };

/// Снимок часов.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub key: Option<Key>,
    pub ms: u32,
    pub seq: u32,
    pub playing: bool,
}

pub fn clock() -> Now {
    Now {
        key: *CLOCK.key.lock().unwrap_or_else(|e| e.into_inner()),
        ms: CLOCK.ms.load(Ordering::Relaxed),
        seq: CLOCK.seq.load(Ordering::Relaxed),
        playing: CLOCK.playing.load(Ordering::Relaxed),
    }
}

fn clock_set(key: Option<Key>, ms: u32) {
    *CLOCK.key.lock().unwrap_or_else(|e| e.into_inner()) = key;
    CLOCK.ms.store(ms, Ordering::Relaxed);
    CLOCK.seq.fetch_add(1, Ordering::Relaxed);
}

pub enum Cmd {
    /// Играть файл голосового (OGG Opus) с доли `at` (0..1).
    Play { key: Key, path: PathBuf, at: f32 },
    /// Играть готовый звук (кружок) с доли `at`.
    PlayClip { key: Key, clip: Arc<Clip>, at: f32 },
    Pause,
    Resume,
    /// Перемотать текущее на долю 0..1.
    Seek(f32),
    Tempo(f32),
    Volume(f32),
    Stop,
}

/// Плеер голосовых: отдельный поток, команды не блокируют интерфейс.
/// Состояние уходит в интерфейс событием [`Event::Voice`].
#[derive(Clone)]
pub struct Player {
    tx: mpsc::Sender<Cmd>,
}

impl Player {
    pub fn new(sink: EventSink) -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new().name("audio".into()).spawn(move || run(rx, sink));
        Self { tx }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

fn run(rx: mpsc::Receiver<Cmd>, sink: EventSink) {
    let shared = Arc::new(Shared {
        pb: Mutex::new(None),
        paused: AtomicBool::new(true),
        ended: AtomicBool::new(false),
        volume: AtomicU32::new(1f32.to_bits()),
    });
    let mut stream: Option<Out> = None;
    let mut cur: Option<(Key, u32, u32)> = None; // сообщение, длительность (мс), частота
    let mut tempo = 1.0f32;
    // Поток после открытия играет (`open_stream` вызывает `play`).
    let mut running = false;
    // Что интерфейс уже показывает: сообщение, секунда, столбик волны, идёт ли звук.
    let shown = std::cell::Cell::new(None::<(Key, u32, u32, bool)>);
    let report = |cur: &Option<(Key, u32, u32)>, playing: bool, ended: bool| {
        if let Some(((chat, id), dur_ms, rate)) = *cur {
            let pos = shared.lock().as_ref().map(|pb| pb.position()).unwrap_or(0);
            let pos_ms = if ended { dur_ms } else { (pos * 1000 / rate as u64) as u32 };
            // Столбик i закрашивается на середине своей доли (как `(i + 0.5) / n` в VoiceRow).
            let bar = ((pos_ms as u64 * 2 * WAVE_BARS as u64 / dur_ms.max(1) as u64 + 1) / 2) as u32;
            let now = ((chat, id), pos_ms / 1000, bar, playing);
            if ended || shown.get() != Some(now) {
                shown.set(Some(now));
                sink.send(Event::Voice { chat, id, pos_ms, dur_ms, playing, ended });
            }
        }
    };
    loop {
        let playing = cur.is_some() && !shared.paused.load(Ordering::Relaxed);
        let cmd = if playing {
            rx.recv_timeout(TICK)
        } else if stream.is_some() {
            rx.recv_timeout(IDLE_CLOSE)
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        // Голосовое: разобрать файл здесь же (десятки КБ, ~1 мс).
        let cmd = match cmd {
            Ok(Cmd::Play { key, path, at }) => {
                let _span = crate::perf::Span::new("voice.open", key.1 as usize);
                match std::fs::read(&path).ok().and_then(|d| Clip::parse(&d)) {
                    Some(clip) => Ok(Cmd::PlayClip { key, clip: Arc::new(clip), at }),
                    None => {
                        sink.send(Event::Error("Не удалось прочитать голосовое сообщение".into()));
                        continue;
                    }
                }
            }
            other => other,
        };
        match cmd {
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) if !playing => {
                // Давно ничего не играет — отпускаем звуковое устройство.
                stream = None;
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Ok(Cmd::Play { .. }) => {}
            Ok(Cmd::PlayClip { key, clip, at }) => {
                // Прежнее сообщение — на паузу (интерфейс покажет кнопку «играть»).
                if let Some(prev) = cur.filter(|c| c.0 != key) {
                    report(&Some(prev), false, false);
                }
                // Поток открыт для другой частоты — открываем заново.
                if stream.as_ref().is_some_and(|o| o.rate != clip.rate) {
                    shared.paused.store(true, Ordering::Relaxed);
                    stream = None;
                }
                if stream.is_none() {
                    match open_stream(shared.clone(), clip.rate) {
                        Ok(s) => (stream, running) = (Some(s), true),
                        Err(e) => {
                            sink.send(Event::Error(format!("Звук: {e}")));
                            continue;
                        }
                    }
                }
                let step = stream.as_ref().map(|s| s.step).unwrap_or(1.0);
                let (dur_ms, rate) = (clip.duration_ms(), clip.rate);
                let at = (clip.total as f64 * at.clamp(0.0, 1.0) as f64) as u64;
                let at = if at + rate as u64 / 10 >= clip.total { 0 } else { at };
                let pb = Playback::new(clip, at, tempo, step);
                *shared.lock() = pb;
                shared.ended.store(false, Ordering::Relaxed);
                shared.paused.store(false, Ordering::Relaxed);
                clock_set(Some(key), (at * 1000 / rate as u64) as u32);
                cur = Some((key, dur_ms, rate));
            }
            Ok(Cmd::Pause) => shared.paused.store(true, Ordering::Relaxed),
            Ok(Cmd::Resume) => {
                let Some((_, _, rate)) = cur else { continue };
                if stream.is_none() {
                    match open_stream(shared.clone(), rate) {
                        Ok(s) => (stream, running) = (Some(s), true),
                        Err(e) => {
                            sink.send(Event::Error(format!("Звук: {e}")));
                            continue;
                        }
                    }
                }
                shared.paused.store(false, Ordering::Relaxed);
            }
            Ok(Cmd::Seek(frac)) => {
                let mut g = shared.lock();
                if let Some(pb) = g.take() {
                    let at = (pb.clip.total as f64 * frac.clamp(0.0, 1.0) as f64) as u64;
                    clock_set(cur.map(|c| c.0), (at * 1000 / pb.clip.rate as u64) as u32);
                    *g = Playback::new(pb.clip.clone(), at, tempo, pb.step);
                    shared.ended.store(false, Ordering::Relaxed);
                }
            }
            Ok(Cmd::Tempo(t)) => {
                tempo = t;
                if let Some(pb) = shared.lock().as_mut() {
                    pb.set_tempo(t);
                }
            }
            Ok(Cmd::Volume(v)) => shared.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed),
            Ok(Cmd::Stop) => {
                shared.paused.store(true, Ordering::Relaxed);
                *shared.lock() = None;
                report(&cur, false, false);
                clock_set(None, 0);
                cur = None;
            }
        }
        let ended = shared.ended.swap(false, Ordering::Relaxed);
        if ended {
            shared.paused.store(true, Ordering::Relaxed);
            report(&cur, false, true);
            *shared.lock() = None;
            clock_set(None, 0);
            cur = None;
        }
        // На паузе звуковой поток стоит: WASAPI не будит процессор.
        let want = !shared.paused.load(Ordering::Relaxed);
        CLOCK.playing.store(want && cur.is_some(), Ordering::Relaxed);
        if let Some(out) = &stream
            && want != running
        {
            use cpal::traits::StreamTrait;
            let _ = if want { out.stream.play() } else { out.stream.pause() };
            running = want;
        }
        if stream.is_none() {
            running = false;
        }
        if !ended {
            report(&cur, want, false);
        }
    }
}

// ═══════════════════════════ волна ═══════════════════════════

/// Волна из `DocumentAttributeAudio.waveform`: 5-битные значения подряд,
/// младшие биты первыми (как у Telegram).
pub fn waveform_decode(packed: &[u8]) -> Vec<u8> {
    let count = packed.len() * 8 / 5;
    (0..count)
        .map(|i| {
            let bit = i * 5;
            let lo = packed[bit / 8] as u16;
            let hi = packed.get(bit / 8 + 1).copied().unwrap_or(0) as u16;
            (((hi << 8 | lo) >> (bit % 8)) & 31) as u8
        })
        .collect()
}

pub fn waveform_encode(vals: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; (vals.len() * 5).div_ceil(8)];
    for (i, &v) in vals.iter().enumerate() {
        let bit = i * 5;
        let v = (v.min(31) as u16) << (bit % 8);
        out[bit / 8] |= v as u8;
        if let Some(b) = out.get_mut(bit / 8 + 1) {
            *b |= (v >> 8) as u8;
        }
    }
    out
}

/// `bars` столбиков высотой 0..1 (максимум в своей части волны, к самому громкому).
pub fn waveform_bars(packed: &[u8], bars: usize) -> Vec<f32> {
    let vals = waveform_decode(packed);
    if vals.is_empty() {
        return vec![0.0; bars];
    }
    let max = vals.iter().copied().max().unwrap_or(0).max(1) as f32;
    (0..bars)
        .map(|b| {
            let (from, to) = (b * vals.len() / bars, ((b + 1) * vals.len() / bars).max(b * vals.len() / bars + 1));
            vals[from..to.min(vals.len())].iter().copied().max().unwrap_or(0) as f32 / max
        })
        .collect()
}

/// Волна по самому звуку (100 значений, упакованных как у Telegram).
pub fn waveform_from_pcm(pcm: &[f32]) -> Vec<u8> {
    const N: usize = 100;
    if pcm.is_empty() {
        return Vec::new();
    }
    let peaks: Vec<f32> = (0..N)
        .map(|i| {
            let part = &pcm[i * pcm.len() / N..((i + 1) * pcm.len() / N).max(i * pcm.len() / N + 1).min(pcm.len())];
            part.iter().fold(0f32, |m, s| m.max(s.abs()))
        })
        .collect();
    let max = peaks.iter().copied().fold(0f32, f32::max).max(1e-6);
    let vals: Vec<u8> = peaks.iter().map(|p| (p / max * 31.0).round() as u8).collect();
    waveform_encode(&vals)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &[u8] = include_bytes!("../assets/demo-voice.ogg");

    #[test]
    fn parses_and_decodes_demo_voice() {
        let clip = Clip::parse(DEMO).expect("parse");
        // ffprobe: 11.349 с.
        assert!((clip.duration_ms() as i64 - 11_349).abs() < 30, "{}", clip.duration_ms());
        // Пакеты сверхширокой и полной полосы — декодируем в 24 кГц.
        assert_eq!(clip.rate, 24_000);
        let t = std::time::Instant::now();
        let pcm = clip.decode_all();
        let took = t.elapsed();
        assert_eq!(pcm.len() as u64, clip.total);
        let peak = pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.1 && peak <= 1.0, "peak {peak}");
        let t = std::time::Instant::now();
        let fast = wsola::stretch(&pcm, NonZeroU32::new(clip.rate).unwrap(), NonZeroU16::new(1).unwrap(), 1.5).unwrap();
        let stretch = t.elapsed();
        assert!((fast.len() as f64 / pcm.len() as f64 - 1.0 / 1.5).abs() < 0.02);
        println!(
            "voice {} ms: decode {took:?} ({:.0}x realtime), wsola 1.5x {stretch:?}",
            clip.duration_ms(),
            clip.duration_ms() as f64 / took.as_secs_f64() / 1000.0
        );
    }

    #[test]
    fn seek_and_playback_positions() {
        let clip = Arc::new(Clip::parse(DEMO).unwrap());
        let total = clip.total;
        for tempo in [1.0, 1.5, 2.0] {
            let mut pb = Playback::new(clip.clone(), total / 2, tempo, 1.0).unwrap();
            assert_eq!(pb.position(), total / 2);
            let mut out = vec![0f32; 960 * 2];
            let mut played = 0usize;
            while pb.fill(&mut out, 2, 1.0) {
                played += 960;
            }
            assert!(pb.position() + 2_000 >= total, "tempo {tempo}: position {} of {total}", pb.position());
            // Вторая половина при ускорении звучит в `tempo` раз короче.
            let expect = (total / 2) as f64 / tempo as f64;
            assert!((played as f64 / expect - 1.0).abs() < 0.03, "tempo {tempo}: {played} vs {expect}");
        }
    }

    #[test]
    fn waveform_roundtrip() {
        let vals: Vec<u8> = (0..100).map(|i| (i * 7 % 32) as u8).collect();
        let packed = waveform_encode(&vals);
        assert_eq!(packed.len(), 63);
        assert_eq!(&waveform_decode(&packed)[..100], &vals[..]);
        let bars = waveform_bars(&packed, 40);
        assert_eq!(bars.len(), 40);
        assert!(bars.iter().all(|b| (0.0..=1.0).contains(b)));
        let clip = Clip::parse(DEMO).unwrap();
        let wf = waveform_from_pcm(&clip.decode_all());
        assert!(waveform_decode(&wf).iter().any(|&v| v == 31));
    }
}

