//! Замеры скорости: включаются флагом `--perf` (или `--bench`), в обычном режиме
//! стоят одну проверку атомарного флага. Результаты пишутся в `data/rustgram.log`
//! с меткой `perf`.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static ENABLED: AtomicBool = AtomicBool::new(false);
static START: OnceLock<Instant> = OnceLock::new();

/// Вызывается первым делом в `main`.
pub fn init(enabled: bool) {
    let _ = START.set(Instant::now());
    ENABLED.store(enabled, Ordering::Relaxed);
    #[cfg(all(windows, target_arch = "x86_64"))]
    if enabled {
        // Частоту TSC меряем в фоне, чтобы не задерживать запуск.
        std::thread::spawn(tsc_per_ms);
    }
}

#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Время с запуска процесса.
pub fn since_start() -> Duration {
    START.get().map(Instant::elapsed).unwrap_or_default()
}

pub fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Отметка этапа запуска: время с начала процесса.
pub fn mark(stage: &str) {
    if enabled() {
        log::info!(target: "rustgram::perf", "startup: {stage} at {:.1} ms", ms(since_start()));
    }
}

/// Замер участка кода: при выходе из области видимости пишет длительность в журнал.
pub struct Span {
    name: &'static str,
    detail: usize,
    start: Option<Instant>,
}

impl Span {
    /// `detail` — размер работы (число строк, сообщений и т.п.), печатается рядом.
    pub fn new(name: &'static str, detail: usize) -> Self {
        Self { name, detail, start: enabled().then(Instant::now) }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(t) = self.start {
            log::info!(target: "rustgram::perf", "{} n={} {:.2} ms", self.name, self.detail, ms(t.elapsed()));
            record(self.name, t.elapsed());
        }
    }
}

// ───────────── сводка для режима --bench ─────────────

thread_local! {
    static SAMPLES: RefCell<Vec<(&'static str, Duration)>> = const { RefCell::new(Vec::new()) };
}

fn record(name: &'static str, d: Duration) {
    SAMPLES.with(|s| s.borrow_mut().push((name, d)));
}

/// Итог по всем замерам UI-потока: число, медиана, максимум.
pub fn summary() -> String {
    SAMPLES.with(|s| {
        let s = s.borrow();
        let mut names: Vec<&'static str> = s.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        names.dedup();
        let mut out = String::new();
        for name in names {
            let mut v: Vec<f64> = s.iter().filter(|(n, _)| *n == name).map(|(_, d)| ms(*d)).collect();
            v.sort_by(|a, b| a.total_cmp(b));
            out.push_str(&format!(
                "\n  {name:<24} x{:<4} median {:>8.2} ms   max {:>8.2} ms",
                v.len(),
                v[v.len() / 2],
                v[v.len() - 1]
            ));
        }
        out
    })
}

// ───────────── время кадра ─────────────

#[derive(Default)]
struct Frames {
    begin: Option<Instant>,
    times: Vec<f64>,
    first_logged: bool,
    last_report: Option<Instant>,
}

thread_local! {
    static FRAMES: RefCell<Frames> = RefCell::new(Frames::default());
}

/// Статистика кадров: время до первого кадра и раз в 5 с — медиана, p95 и максимум отрисовки.
pub fn watch_frames(window: &slint::Window) {
    if !enabled() {
        return;
    }
    let res = window.set_rendering_notifier(|state, _| {
        use slint::RenderingState::*;
        FRAMES.with(|f| {
            let mut f = f.borrow_mut();
            match state {
                BeforeRendering => f.begin = Some(Instant::now()),
                AfterRendering => {
                    let Some(b) = f.begin.take() else { return };
                    if !f.first_logged {
                        f.first_logged = true;
                        log::info!(target: "rustgram::perf", "first frame at {:.1} ms", ms(since_start()));
                    }
                    f.times.push(ms(b.elapsed()));
                    let due = f.last_report.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
                    if due && f.times.len() >= 10 {
                        let mut v = std::mem::take(&mut f.times);
                        v.sort_by(|a, b| a.total_cmp(b));
                        log::info!(
                            target: "rustgram::perf",
                            "frames x{} render median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
                            v.len(),
                            v[v.len() / 2],
                            v[v.len() * 95 / 100],
                            v[v.len() - 1]
                        );
                        f.last_report = Some(Instant::now());
                    }
                }
                _ => {}
            }
        });
    });
    if let Err(e) = res {
        log::warn!("perf: rendering notifier unavailable: {e:?}");
    }
}

/// Процессорное время процесса (user + kernel) с запуска, мс.
///
/// Считается по тактам (`QueryProcessCycleTime`): `GetProcessTimes` учитывает
/// время квантами по 15,6 мс и не видит короткие пробуждения — звуковой поток,
/// таймеры, отдельные кадры. Такты переводятся в мс по частоте TSC.
pub fn cpu_ms() -> f64 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(p: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
            fn QueryProcessCycleTime(p: isize, cycles: *mut u64) -> i32;
        }
        #[cfg(target_arch = "x86_64")]
        {
            let mut cycles = 0u64;
            // SAFETY: псевдодескриптор текущего процесса, вывод — одно 64-битное число.
            if unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut cycles) } != 0 {
                return cycles as f64 / tsc_per_ms();
            }
        }
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: FILETIME — это 64-битное число в единицах по 100 нс.
        if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) } != 0 {
            return (k + u) as f64 / 10_000.0;
        }
    }
    0.0
}

/// Процессорное время текущего потока, мс (по тактам, как [`cpu_ms`]).
pub fn thread_cpu_ms() -> f64 {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> isize;
            fn QueryThreadCycleTime(t: isize, cycles: *mut u64) -> i32;
        }
        let mut cycles = 0u64;
        // SAFETY: псевдодескриптор текущего потока, вывод — одно 64-битное число.
        if unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) } != 0 {
            return cycles as f64 / tsc_per_ms();
        }
    }
    0.0
}

/// Частота счётчика тактов (TSC), тактов в мс. Меряется один раз за 50 мс.
#[cfg(all(windows, target_arch = "x86_64"))]
fn tsc_per_ms() -> f64 {
    static TSC: OnceLock<f64> = OnceLock::new();
    *TSC.get_or_init(|| {
        // SAFETY: rdtsc есть на всех x86_64.
        let (t, c) = (Instant::now(), unsafe { std::arch::x86_64::_rdtsc() });
        std::thread::sleep(Duration::from_millis(50));
        let cycles = unsafe { std::arch::x86_64::_rdtsc() } - c;
        cycles as f64 / (t.elapsed().as_secs_f64() * 1000.0)
    })
}

/// Занятая процессом память (рабочий набор), МБ.
pub fn rss_mb() -> f64 {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct Counters {
            cb: u32,
            page_faults: u32,
            peak_ws: usize,
            ws: usize,
            peak_paged_pool: usize,
            paged_pool: usize,
            peak_nonpaged_pool: usize,
            nonpaged_pool: usize,
            pagefile: usize,
            peak_pagefile: usize,
        }
        #[link(name = "psapi")]
        unsafe extern "system" {
            fn GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
        }
        let mut c = Counters { cb: size_of::<Counters>() as u32, ..Default::default() };
        // SAFETY: структура совпадает с PROCESS_MEMORY_COUNTERS, размер передан в `cb`.
        let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        if ok != 0 {
            return c.ws as f64 / (1024.0 * 1024.0);
        }
    }
    0.0
}
