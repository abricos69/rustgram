//! Раскладка альбома (несколько фото и видео одним сообщением) — алгоритм
//! Telegram (как в Telegram Desktop, `grouped_layout.cpp`, и в мобильных
//! клиентах): 2–4 элемента — готовые схемы по пропорциям, 5 и больше (или
//! очень широкие кадры) — перебор разбиений на 2–4 ряда, ближайший по высоте
//! к 4/3 ширины. Так альбомы выглядят так же, как в официальных клиентах.

/// Прямоугольник ячейки (логические пиксели).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

/// Ячейки альбома: `sizes` — исходные размеры (ширина, высота), `max_w` —
/// ширина альбома, `min_w` — минимальная ширина ячейки, `gap` — промежуток.
pub fn layout(sizes: &[(f32, f32)], max_w: f32, min_w: f32, gap: f32) -> Vec<Rect> {
    let ratios: Vec<f32> = sizes
        .iter()
        .map(|&(w, h)| if w > 0.0 && h > 0.0 { w / h } else { 1.0 })
        .collect();
    let n = ratios.len();
    if n == 0 {
        return Vec::new();
    }
    // Как во всех клиентах: среднее считается с лишней единицей в сумме.
    let average = (1.0 + ratios.iter().sum::<f32>()) / n as f32;
    if n == 1 {
        let h = (max_w / ratios[0]).min(max_w).round();
        return vec![rect(0.0, 0.0, max_w, h)];
    }
    if n >= 5 || ratios.iter().any(|&r| r > 2.0) {
        return complex(&ratios, average, max_w, min_w, gap);
    }
    // Простые схемы — в квадрат (как во всех клиентах), сложная — в 4/3 ширины.
    let l = Simple { r: &ratios, max_w, max_h: max_w, min_w, gap };
    let p: String = ratios
        .iter()
        .map(|&r| if r > 1.2 { 'w' } else if r < 0.8 { 'n' } else { 'q' })
        .collect();
    match n {
        2 if p == "ww" && average > 1.4 * (l.max_w / l.max_h) && ratios[1] - ratios[0] < 0.2 => l.two_top_bottom(),
        2 if p == "ww" || p == "qq" => l.two_equal(),
        2 => l.two_left_right(),
        3 if p.starts_with('n') => l.three_left(),
        3 => l.three_top(),
        _ if p.starts_with('w') => l.four_top(),
        _ => l.four_left(),
    }
}

/// Готовые схемы для 2–4 элементов (высота — не больше ширины).
struct Simple<'a> {
    r: &'a [f32],
    max_w: f32,
    max_h: f32,
    min_w: f32,
    gap: f32,
}

impl Simple<'_> {
    fn two_top_bottom(&self) -> Vec<Rect> {
        let (r, w) = (self.r, self.max_w);
        let h = (w / r[0]).min(w / r[1]).min((self.max_h - self.gap) / 2.0).round();
        vec![rect(0.0, 0.0, w, h), rect(0.0, h + self.gap, w, h)]
    }

    fn two_equal(&self) -> Vec<Rect> {
        let r = self.r;
        let w = ((self.max_w - self.gap) / 2.0).floor();
        let h = (w / r[0]).min(w / r[1]).min(self.max_h).round();
        vec![rect(0.0, 0.0, w, h), rect(w + self.gap, 0.0, w, h)]
    }

    fn two_left_right(&self) -> Vec<Rect> {
        let (r, gap) = (self.r, self.gap);
        let min = (self.min_w * 1.5).round();
        let free = self.max_w - gap;
        let second = (0.4 * free).max(free / r[0] / (1.0 / r[0] + 1.0 / r[1])).round().min(free - min);
        let first = free - second;
        let h = (first / r[0]).min(second / r[1]).round().min(self.max_h);
        vec![rect(0.0, 0.0, first, h), rect(first + gap, 0.0, second, h)]
    }

    fn three_left(&self) -> Vec<Rect> {
        let (r, gap) = (self.r, self.gap);
        let first_h = self.max_h;
        let third_h = ((self.max_h - gap) / 2.0).min(r[1] * (self.max_w - gap) / (r[2] + r[1])).round();
        let second_h = first_h - third_h - gap;
        let right_w = ((self.max_w - gap) / 2.0).min(third_h * r[2]).min(second_h * r[1]).round().max(self.min_w);
        let left_w = (first_h * r[0]).round().min(self.max_w - gap - right_w);
        vec![
            rect(0.0, 0.0, left_w, first_h),
            rect(left_w + gap, 0.0, right_w, second_h),
            rect(left_w + gap, second_h + gap, right_w, third_h),
        ]
    }

    fn three_top(&self) -> Vec<Rect> {
        let (r, gap) = (self.r, self.gap);
        let first_w = self.max_w;
        let first_h = (first_w / r[0]).min((self.max_h - gap) * 0.66).round();
        let second_w = ((self.max_w - gap) / 2.0).floor();
        let second_h = (second_w / r[1]).min(second_w / r[2]).round().min(self.max_h - first_h - gap);
        let third_w = first_w - second_w - gap;
        vec![
            rect(0.0, 0.0, first_w, first_h),
            rect(0.0, first_h + gap, second_w, second_h),
            rect(second_w + gap, first_h + gap, third_w, second_h),
        ]
    }

    fn four_top(&self) -> Vec<Rect> {
        let (r, gap) = (self.r, self.gap);
        let w = self.max_w;
        let h0 = (w / r[0]).min((self.max_h - gap) * 0.66).round();
        let h = ((self.max_w - 2.0 * gap) / (r[1] + r[2] + r[3])).round();
        let w0 = ((self.max_w - 2.0 * gap) * 0.4).min(h * r[1]).round().max(self.min_w);
        let w2 = self.min_w.max((self.max_w - 2.0 * gap) * 0.33).max(h * r[3]).round();
        let w1 = w - w0 - w2 - 2.0 * gap;
        let h1 = (self.max_h - h0 - gap).min(h);
        vec![
            rect(0.0, 0.0, w, h0),
            rect(0.0, h0 + gap, w0, h1),
            rect(w0 + gap, h0 + gap, w1, h1),
            rect(w0 + gap + w1 + gap, h0 + gap, w2, h1),
        ]
    }

    fn four_left(&self) -> Vec<Rect> {
        let (r, gap) = (self.r, self.gap);
        let h = self.max_h;
        let w0 = (h * r[0]).min((self.max_w - gap) * 0.6).round();
        let w = ((self.max_h - 2.0 * gap) / (1.0 / r[1] + 1.0 / r[2] + 1.0 / r[3])).round();
        let h0 = (w / r[1]).round();
        let h1 = (w / r[2]).round();
        let h2 = h - h0 - h1 - 2.0 * gap;
        let w1 = self.min_w.max((self.max_w - w0 - gap).min(w));
        vec![
            rect(0.0, 0.0, w0, h),
            rect(w0 + gap, 0.0, w1, h0),
            rect(w0 + gap, h0 + gap, w1, h1),
            rect(w0 + gap, h0 + h1 + 2.0 * gap, w1, h2),
        ]
    }
}

/// 5 и больше элементов: разбиения на 2–4 ряда (до 3 в ряду, у узких
/// альбомов во втором ряду до 4), выбирается ближайшее по высоте к 4/3 ширины;
/// ряды с меньшим числом снимков, чем у предыдущего, и слишком низкие ряды — штраф.
fn complex(ratios: &[f32], average: f32, max_w: f32, min_w: f32, gap: f32) -> Vec<Rect> {
    // Пропорции обрезаются: слишком узкие и слишком широкие кадры не ломают ряды.
    let r: Vec<f32> = ratios
        .iter()
        .map(|&x| if average > 1.1 { x.clamp(1.0, 2.75) } else { x.clamp(0.6667, 1.0) })
        .collect();
    let n = r.len();
    let max_h = max_w * 4.0 / 3.0;
    let row_h = |from: usize, count: usize| -> f32 {
        let sum: f32 = r[from..from + count].iter().sum();
        (max_w - (count as f32 - 1.0) * gap) / sum
    };
    let mut attempts: Vec<Vec<usize>> = Vec::new();
    for a in 1..n {
        if a <= 3 && n - a <= 3 {
            attempts.push(vec![a, n - a]);
        }
    }
    let second_max = if average < 0.85 { 4 } else { 3 };
    for a in 1..n.saturating_sub(1) {
        for b in 1..n - a {
            let c = n - a - b;
            if a <= 3 && b <= second_max && c <= 3 {
                attempts.push(vec![a, b, c]);
            }
        }
    }
    for a in 1..n.saturating_sub(1) {
        for b in 1..n - a {
            for c in 1..(n - a - b) {
                let d = n - a - b - c;
                if a <= 3 && b <= 3 && c <= 3 && d <= 3 {
                    attempts.push(vec![a, b, c, d]);
                }
            }
        }
    }
    let mut best: Option<(f32, Vec<usize>, Vec<f32>)> = None;
    for counts in attempts {
        let mut heights = Vec::with_capacity(counts.len());
        let mut from = 0;
        for &c in &counts {
            heights.push(row_h(from, c));
            from += c;
        }
        let total = heights.iter().sum::<f32>() + gap * (counts.len() as f32 - 1.0);
        let min_row = heights.iter().copied().fold(f32::MAX, f32::min);
        let bad1 = if min_row < min_w { 1.5 } else { 1.0 };
        let bad2 = if counts.windows(2).any(|w| w[0] > w[1]) { 1.5 } else { 1.0 };
        let diff = (total - max_h).abs() * bad1 * bad2;
        if best.as_ref().is_none_or(|b| diff < b.0) {
            best = Some((diff, counts, heights));
        }
    }
    let Some((_, counts, heights)) = best else {
        // Сюда не попадаем (n ≥ 2), но на всякий случай — в один ряд.
        let h = row_h(0, n).round();
        let w = ((max_w - gap * (n as f32 - 1.0)) / n as f32).floor();
        return (0..n).map(|i| rect(i as f32 * (w + gap), 0.0, w, h)).collect();
    };
    let mut out = Vec::with_capacity(n);
    let (mut i, mut y) = (0, 0.0f32);
    for (&count, &line_h) in counts.iter().zip(&heights) {
        let h = line_h.round();
        let mut x = 0.0f32;
        for col in 0..count {
            let w = if col == count - 1 { max_w - x } else { (r[i] * line_h).round() };
            out.push(rect(x, y, w, h));
            x += w + gap;
            i += 1;
        }
        y += h + gap;
    }
    out
}

/// Размер всего альбома.
pub fn bounds(cells: &[Rect]) -> (f32, f32) {
    cells.iter().fold((0.0f32, 0.0f32), |(w, h), c| (w.max(c.x + c.w), h.max(c.y + c.h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f32 = 360.0;
    const MIN: f32 = 100.0;
    const GAP: f32 = 2.0;

    /// Ячейки не выходят за ширину, не пересекаются и не пустые.
    fn check(sizes: &[(f32, f32)]) -> Vec<Rect> {
        let cells = layout(sizes, W, MIN, GAP);
        assert_eq!(cells.len(), sizes.len());
        for (i, a) in cells.iter().enumerate() {
            assert!(a.w >= 1.0 && a.h >= 1.0, "{sizes:?}: пустая ячейка {a:?}");
            assert!(a.x >= 0.0 && a.y >= 0.0 && a.x + a.w <= W + 0.5, "{sizes:?}: за краем {a:?}");
            for b in &cells[i + 1..] {
                let apart = a.x + a.w <= b.x + 0.5
                    || b.x + b.w <= a.x + 0.5
                    || a.y + a.h <= b.y + 0.5
                    || b.y + b.h <= a.y + 0.5;
                assert!(apart, "{sizes:?}: пересекаются {a:?} и {b:?}");
            }
        }
        cells
    }

    const LAND: (f32, f32) = (1280.0, 853.0);
    const PORT: (f32, f32) = (853.0, 1280.0);
    const SQ: (f32, f32) = (1000.0, 1000.0);
    const PANO: (f32, f32) = (1600.0, 600.0);

    #[test]
    fn two_landscapes_stack_and_two_squares_sit_side_by_side() {
        // Две горизонтальных с близкими пропорциями — одна над другой, как в Telegram.
        let c = check(&[LAND, LAND]);
        assert_eq!((c[0].x, c[1].x), (0.0, 0.0));
        assert!(c[1].y > c[0].y);
        // Два квадрата — рядом, поровну, во всю ширину.
        let c = check(&[SQ, SQ]);
        assert_eq!(c[0].y, c[1].y);
        assert_eq!(c[0].w, c[1].w);
        assert_eq!(bounds(&c).0, W);
    }

    #[test]
    fn two_wide_panoramas_stack() {
        let c = check(&[PANO, PANO]);
        // Очень широкие — уходят в «сложную» раскладку (пропорция > 2): два ряда.
        assert!(c[1].y > c[0].y);
    }

    #[test]
    fn portrait_first_of_three_goes_left() {
        let c = check(&[PORT, LAND, LAND]);
        assert_eq!(c[0].x, 0.0);
        assert_eq!(c[1].x, c[2].x);
        assert!(c[2].y > c[1].y);
        // Высота — не больше ширины альбома.
        assert!(bounds(&c).1 <= W);
    }

    #[test]
    fn landscape_first_of_four_goes_on_top() {
        let c = check(&[LAND, SQ, PORT, SQ]);
        assert_eq!(c[0].w, W);
        assert!(c[1..].iter().all(|x| x.y > c[0].y && x.y == c[1].y));
    }

    #[test]
    fn many_items_fill_rows() {
        for n in 5..=10 {
            let sizes: Vec<(f32, f32)> = (0..n).map(|i| [LAND, PORT, SQ][i % 3]).collect();
            let c = check(&sizes);
            // Ряды — во всю ширину альбома.
            let (w, h) = bounds(&c);
            assert!((w - W).abs() < 0.5, "n = {n}: ширина {w}");
            assert!(h > 150.0 && h < W * 4.0 / 3.0 * 1.6, "n = {n}: высота {h}");
        }
    }

    #[test]
    fn mixed_two_and_three() {
        check(&[PORT, PORT]);
        check(&[SQ, PORT]);
        check(&[LAND, PORT]);
        check(&[SQ, SQ, SQ]);
        check(&[PORT, PORT, PORT, PORT]);
        check(&[(0.0, 0.0), LAND]);
    }
}
