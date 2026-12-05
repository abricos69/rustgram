//! Фон окна (цвет, узор из точек, две мягкие цветные подсветки), отрисованный
//! заранее в одну картинку под размер окна.
//!
//! Раньше Slint считал радиальные градиенты 1000×1000 при каждой перерисовке:
//! при программном рендере это вычисление на каждый пиксель под каждым
//! изменившимся элементом (стикер, прокрутка, наведение). Готовая картинка
//! перерисовывается простым копированием пикселей.

use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Theme.bg из globals.slint.
const BG: [f32; 3] = [0x0f as f32, 0x0f as f32, 0x12 as f32];

/// Наложить цвет `c` (0..255) с непрозрачностью `a` (0..1) на пиксель.
#[inline]
fn blend(px: &mut [f32; 3], c: [f32; 3], a: f32) {
    for i in 0..3 {
        px[i] += (c[i] - px[i]) * a;
    }
}

fn hex(c: u32) -> [f32; 3] {
    [((c >> 16) & 0xff) as f32, ((c >> 8) & 0xff) as f32, (c & 0xff) as f32]
}

/// Подсветка: радиальный градиент от `alpha` в центре до 0 на 70% радиуса
/// (как `@radial-gradient(circle, color 0%, transparent 70%)` в Slint).
struct Glow {
    cx: f32,
    cy: f32,
    r: f32,
    color: [f32; 3],
    alpha: f32,
}

/// Фон размером `w`×`h` физических пикселей при масштабе `scale`.
pub fn render(w: u32, h: u32, scale: f32) -> SharedPixelBuffer<Rgba8Pixel> {
    let (lw, lh) = (w as f32 / scale, h as f32 / scale);
    // Координаты подсветок — как у прямоугольников в app.slint (логические px).
    // Радиус `circle` в Slint — до дальнего угла (половина диагонали квадрата).
    let r = |half: f32| half * std::f32::consts::SQRT_2 * 0.7;
    let glows = [
        Glow { cx: lw - 520.0 + 500.0, cy: -420.0 + 500.0, r: r(500.0), color: hex(0x8774e1), alpha: 0x33 as f32 / 255.0 },
        Glow { cx: -420.0 + 480.0, cy: lh - 560.0 + 480.0, r: r(480.0), color: hex(0x4f7dff), alpha: 0x1f as f32 / 255.0 },
    ];
    // Узор: плитка 44×44 с четырьмя точками (как icons/dots.svg).
    let dots = [
        (11.0, 11.0, 1.6, hex(0xa38fff), 0.30),
        (33.0, 33.0, 1.6, hex(0xa38fff), 0.30),
        (33.0, 11.0, 0.9, hex(0xffffff), 0.10),
        (11.0, 33.0, 0.9, hex(0xffffff), 0.10),
    ];
    let tile = (44.0 * scale).round().max(1.0) as u32;
    let mut tile_px = vec![[0f32; 4]; (tile * tile) as usize];
    for ty in 0..tile {
        for tx in 0..tile {
            let (x, y) = ((tx as f32 + 0.5) / scale, (ty as f32 + 0.5) / scale);
            let mut a_sum = [0f32; 4];
            for (dx, dy, r, c, a) in dots {
                let d = ((x - dx).powi(2) + (y - dy).powi(2)).sqrt();
                // Сглаженный край шириной в один физический пиксель.
                let cover = (r - d + 0.5 / scale).clamp(0.0, 1.0 / scale) * scale;
                if cover > 0.0 {
                    a_sum = [c[0], c[1], c[2], a * cover];
                }
            }
            tile_px[(ty * tile + tx) as usize] = a_sum;
        }
    }

    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let out = buf.make_mut_slice();
    for y in 0..h {
        let ly = (y as f32 + 0.5) / scale;
        for x in 0..w {
            let lx = (x as f32 + 0.5) / scale;
            let mut px = BG;
            let t = tile_px[((y % tile) * tile + x % tile) as usize];
            if t[3] > 0.0 {
                blend(&mut px, [t[0], t[1], t[2]], t[3]);
            }
            for g in &glows {
                let d = ((lx - g.cx).powi(2) + (ly - g.cy).powi(2)).sqrt();
                if d < g.r {
                    blend(&mut px, g.color, g.alpha * (1.0 - d / g.r));
                }
            }
            out[(y * w + x) as usize] = Rgba8Pixel { r: px[0] as u8, g: px[1] as u8, b: px[2] as u8, a: 255 };
        }
    }
    buf
}
