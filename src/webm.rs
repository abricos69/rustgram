//! Видеостикеры: WebM с VP9 и прозрачностью — всё на чистом Rust.
//!
//! Прозрачность в WebM лежит отдельным VP9-потоком в `BlockAdditional`
//! (`alpha_mode = 1`), поэтому WebM разбирается здесь же (минимальный разбор
//! EBML: кластеры, блоки, их дополнения), а цвет и альфа декодируются двумя
//! декодерами `vp9dec` (побитово совпадает с libvpx, без зависимостей).
//!
//! Как и TGS, стикер декодируется один раз в размер показа, кадры (RGBA с
//! премультипликацией, LZ4) идут в общий кэш анимаций и играют от общего тикера.

use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image as FirImage};
use vp9dec::{Decoder, DecoderLimits, PlaneData};

use crate::anim::{Frames, MAX_FPS};

/// Кадр контейнера: время (мс), VP9-кадр цвета, VP9-кадр альфы.
struct Packet {
    ts: i64,
    color: Vec<u8>,
    alpha: Option<Vec<u8>>,
}

// ═══════════════════════════ WebM (EBML) ═══════════════════════════

const SEGMENT: u64 = 0x1853_8067;
const CLUSTER: u64 = 0x1F43_B675;
const TIMECODE: u64 = 0xE7;
const SIMPLE_BLOCK: u64 = 0xA3;
const BLOCK_GROUP: u64 = 0xA0;
const BLOCK: u64 = 0xA1;
const BLOCK_ADDITIONS: u64 = 0x75A1;
const BLOCK_MORE: u64 = 0xA6;
const BLOCK_ADD_ID: u64 = 0xEE;
const BLOCK_ADDITIONAL: u64 = 0xA5;

/// Число переменной длины EBML. `strip` — убрать маркер длины (размеры), иначе
/// оставить (идентификаторы элементов). Размер «неизвестен» → `u64::MAX`.
fn vint(b: &[u8], strip: bool) -> Option<(u64, usize)> {
    let first = *b.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || b.len() < len {
        return None;
    }
    let mut v = if strip { first as u64 & ((1u64 << (8 - len)) - 1) } else { first as u64 };
    for &x in &b[1..len] {
        v = v << 8 | x as u64;
    }
    if strip && v == (1u64 << (7 * len)) - 1 {
        v = u64::MAX;
    }
    Some((v, len))
}

/// Элементы подряд: (идентификатор, содержимое).
fn elements(mut b: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    std::iter::from_fn(move || {
        let (id, il) = vint(b, false)?;
        let (size, sl) = vint(b.get(il..)?, true)?;
        let start = il + sl;
        let end = if size == u64::MAX { b.len() } else { start.checked_add(size as usize)?.min(b.len()) };
        let body = b.get(start..end)?;
        b = &b[end..];
        Some((id, body))
    })
}

fn uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0, |a, &x| a << 8 | x as u64)
}

fn demux(b: &[u8], cluster_ts: &mut i64, out: &mut Vec<Packet>) {
    for (id, body) in elements(b) {
        match id {
            SEGMENT | CLUSTER => demux(body, cluster_ts, out),
            TIMECODE => *cluster_ts = uint(body) as i64,
            SIMPLE_BLOCK => block(body, *cluster_ts, None, out),
            BLOCK_GROUP => {
                let (mut blk, mut alpha) = (None, None);
                for (cid, cb) in elements(body) {
                    match cid {
                        BLOCK => blk = Some(cb),
                        BLOCK_ADDITIONS => alpha = additional(cb),
                        _ => {}
                    }
                }
                if let Some(blk) = blk {
                    block(blk, *cluster_ts, alpha, out);
                }
            }
            _ => {}
        }
    }
}

/// Дополнение блока с идентификатором 1 — альфа-канал.
fn additional(b: &[u8]) -> Option<Vec<u8>> {
    elements(b).filter(|(id, _)| *id == BLOCK_MORE).find_map(|(_, more)| {
        let mut add_id = 1;
        let mut data = None;
        for (id, v) in elements(more) {
            match id {
                BLOCK_ADD_ID => add_id = uint(v),
                BLOCK_ADDITIONAL => data = Some(v.to_vec()),
                _ => {}
            }
        }
        if add_id == 1 { data } else { None }
    })
}

fn block(b: &[u8], cluster_ts: i64, alpha: Option<Vec<u8>>, out: &mut Vec<Packet>) {
    let Some((_track, tl)) = vint(b, true) else { return };
    let Some(head) = b.get(tl..tl + 3) else { return };
    // Видео в WebM без «лейсинга»: один кадр на блок.
    if head[2] & 0x06 != 0 {
        return;
    }
    let rel = i16::from_be_bytes([head[0], head[1]]) as i64;
    out.push(Packet { ts: cluster_ts + rel, color: b[tl + 3..].to_vec(), alpha });
}

// ═══════════════════════════ декодирование ═══════════════════════════

/// Последний показываемый кадр пакета (суперкадр может содержать скрытые).
fn visible(dec: &mut Decoder, data: &[u8]) -> Option<vp9dec::Frame> {
    dec.decode_frame(data).ok()?.into_iter().filter_map(|f| f.frame).next_back()
}

fn u8_plane(p: &PlaneData) -> Option<&[u8]> {
    match p {
        PlaneData::U8(v) => Some(v),
        PlaneData::U16(_) => None,
    }
}

/// WebM-стикер → кадры размером не больше `size`×`size` (пропорции сохраняются).
pub fn render_webm(data: &[u8], size: u32) -> Option<Frames> {
    let _span = crate::perf::Span::new("webm.render", data.len());
    let mut packets = Vec::new();
    demux(data, &mut 0, &mut packets);
    let first = packets.first()?.ts;
    let last = packets.last()?.ts;
    // Длительность кадра — по меткам времени (TimecodeScale у стикеров — 1 мс).
    let native_ms = if packets.len() > 1 { (last - first) as f32 / (packets.len() - 1) as f32 } else { 33.3 };
    let native_ms = native_ms.clamp(8.0, 1000.0);
    let step = (1000.0 / MAX_FPS / native_ms).round().max(1.0) as usize;

    let limits = DecoderLimits { max_luma_samples: 1 << 22, max_width: 2048, max_height: 2048 };
    let (mut color, mut alpha) = (Decoder::with_limits(limits), Decoder::with_limits(limits));
    let mut resizer = Resizer::new();
    let (mut frames, mut out_size) = (Vec::new(), (0, 0));
    let (mut rgba, mut opaque) = (Vec::new(), Vec::new());
    for (i, p) in packets.iter().enumerate() {
        // Каждый кадр нужно декодировать (на него ссылаются следующие), но
        // переводить и хранить — только те, что будут показаны.
        let Some(cf) = visible(&mut color, &p.color) else { continue };
        let af = p.alpha.as_deref().and_then(|a| visible(&mut alpha, a));
        if i % step != 0 {
            continue;
        }
        let (w, h) = (cf.width, cf.height);
        let (y, u, v) = (u8_plane(&cf.y)?, u8_plane(&cf.u)?, u8_plane(&cf.v)?);
        let a = match af.as_ref().filter(|f| (f.width, f.height) == (w, h)).and_then(|f| u8_plane(&f.y)) {
            Some(a) => a,
            None => {
                opaque.resize((w * h) as usize, 255u8);
                &opaque[..]
            }
        };
        let cw = w.div_ceil(2);
        let img = yuvutils_rs::YuvPlanarImageWithAlpha {
            y_plane: y,
            y_stride: w,
            u_plane: u,
            u_stride: cw,
            v_plane: v,
            v_stride: cw,
            a_plane: a,
            a_stride: w,
            width: w,
            height: h,
        };
        rgba.resize((w * h * 4) as usize, 0);
        yuvutils_rs::yuv420_alpha_to_rgba(
            &img,
            &mut rgba,
            w * 4,
            yuvutils_rs::YuvRange::Limited,
            yuvutils_rs::YuvStandardMatrix::Bt601,
            true,
        )
        .ok()?;
        // Уменьшить до размера показа. Пиксели уже с премультипликацией —
        // каналы масштабируются независимо, без отдельной обработки альфы.
        let scale = (size as f32 / w.max(h) as f32).min(1.0);
        let (tw, th) = (((w as f32 * scale).round() as u32).max(1), ((h as f32 * scale).round() as u32).max(1));
        out_size = (tw, th);
        let packed = if (tw, th) == (w, h) {
            lz4_flex::block::compress(&rgba)
        } else {
            let src = FirImage::from_slice_u8(w, h, &mut rgba, PixelType::U8x4).ok()?;
            let mut dst = FirImage::new(tw, th, PixelType::U8x4);
            let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear)).use_alpha(false);
            resizer.resize(&src, &mut dst, &opts).ok()?;
            lz4_flex::block::compress(dst.buffer())
        };
        frames.push(packed);
    }
    if frames.is_empty() {
        return None;
    }
    Some(Frames::rgba(out_size.0, out_size.1, native_ms * step as f32, frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &[u8] = include_bytes!("../assets/demo-sticker.webm");

    #[test]
    fn demuxes_color_and_alpha() {
        let mut packets = Vec::new();
        demux(DEMO, &mut 0, &mut packets);
        assert!(packets.len() >= 30);
        assert!(packets.iter().all(|p| p.alpha.is_some()), "у демо-стикера есть прозрачность");
        assert!(packets.windows(2).all(|w| w[1].ts > w[0].ts));
    }

    #[test]
    fn renders_demo_video_sticker() {
        let t = std::time::Instant::now();
        let frames = render_webm(DEMO, 192).expect("render");
        let took = t.elapsed();
        assert!(frames.len() >= 30);
        let img = frames.image(0).unwrap().to_rgba8_premultiplied().unwrap();
        assert_eq!((img.width(), img.height()), (192, 192));
        // Есть и прозрачные, и непрозрачные пиксели.
        let px = img.as_slice();
        assert!(px.iter().any(|p| p.a == 0) && px.iter().any(|p| p.a == 255));
        println!(
            "demo video sticker: {} frames, {} ms/frame, rendered in {took:?}, {} KB compressed",
            frames.len(),
            frames.frame_ms(),
            frames.bytes / 1024
        );
    }
}
