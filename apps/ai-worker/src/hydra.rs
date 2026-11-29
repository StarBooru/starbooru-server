//! Hydra 3.5, RedRocket's tagger trained on e621, through its ONNX export.
//!
//! The picture goes in as 16 px patches, up to 1024 of them, keeping its
//! shape: each side is cut to a multiple of 16 the way libvips resizes, in
//! linear light with the MKS2013 kernel, as Hydra's own code does
//! (`hydra/image.py`, `hydra/model.py`). The position of each patch comes
//! from a 16 × 16 table stretched to the grid, as SigLIP 2 does.

use std::collections::HashMap;
use std::rc::Rc;

use image::RgbImage;
use image::imageops::FilterType;
use ort::inputs;
use serde::Deserialize;
use starbooru_core::ai_worker::DAMAGED_MODEL;
use starbooru_core::e621::{Found, Kind};

use crate::onnx;
use crate::runtime::Runtime;

const PATCH: usize = 16;
const MAX_PATCHES: usize = 1024;
const PATCH_VALUES: usize = PATCH * PATCH * 3;
const TABLE_SIDE: usize = 16;
const WIDTH: usize = 1152;

/// One row of `tags.json`.
#[derive(Deserialize)]
struct Row {
    name: String,
    category: String,
    /// `None`: the tag never fires.
    threshold: Option<f32>,
    #[serde(default)]
    implies: Vec<String>,
}

#[derive(Deserialize)]
struct List {
    tags: Vec<Row>,
}

/// What the model needs besides its graph.
pub struct Labels {
    names: Vec<String>,
    kinds: Vec<Option<Kind>>,
    thresholds: Vec<f32>,
    /// By index, the tags each one implies.
    implied: Vec<Vec<usize>>,
    /// By name, for [`starbooru_core::e621`].
    pub implies: HashMap<String, Vec<String>>,
    /// The 16 × 16 table of positions, 1152 values each.
    table: Vec<f32>,
}

fn labels(rt: &mut Runtime, component: &str) -> Result<Rc<Labels>, String> {
    if let Some(known) = rt.hydra.get(component) {
        return Ok(known.clone());
    }
    let text =
        std::fs::read_to_string(rt.file(component, "tags.json")?).map_err(|_| DAMAGED_MODEL)?;
    // Python wrote the tags that never fire with `Infinity`, which isn't
    // JSON.
    let text = text.replace(": Infinity", ": null");
    let list: List = serde_json::from_str(&text).map_err(|_| DAMAGED_MODEL)?;
    let index: HashMap<&str, usize> = list
        .tags
        .iter()
        .enumerate()
        .map(|(i, r)| (r.name.as_str(), i))
        .collect();
    let implied = list
        .tags
        .iter()
        .map(|r| {
            r.implies
                .iter()
                .filter_map(|n| index.get(n.as_str()).copied())
                .collect()
        })
        .collect();
    let implies = list
        .tags
        .iter()
        .filter(|r| !r.implies.is_empty())
        .map(|r| (r.name.clone(), r.implies.clone()))
        .collect();
    let bytes = std::fs::read(rt.file(component, "pos_embed.npy")?).map_err(|_| DAMAGED_MODEL)?;
    let table = npy_floats(&bytes, &[TABLE_SIDE, TABLE_SIDE, WIDTH]).ok_or(DAMAGED_MODEL)?;
    let labels = Rc::new(Labels {
        names: list.tags.iter().map(|r| r.name.clone()).collect(),
        kinds: list.tags.iter().map(|r| Kind::parse(&r.category)).collect(),
        thresholds: list
            .tags
            .iter()
            .map(|r| r.threshold.unwrap_or(f32::INFINITY))
            .collect(),
        implied,
        implies,
        table,
    });
    rt.hydra.insert(component.to_string(), labels.clone());
    Ok(labels)
}

/// The values of a NumPy file of little-endian 32-bit floats in C order,
/// when its shape is `shape`.
fn npy_floats(bytes: &[u8], shape: &[usize]) -> Option<Vec<f32>> {
    let rest = bytes.strip_prefix(b"\x93NUMPY")?;
    let (major, rest) = rest.split_first()?;
    let (_, rest) = rest.split_first()?;
    let (len, rest) = match major {
        1 => {
            let (n, rest) = rest.split_first_chunk::<2>()?;
            (usize::from(u16::from_le_bytes(*n)), rest)
        }
        _ => {
            let (n, rest) = rest.split_first_chunk::<4>()?;
            (usize::try_from(u32::from_le_bytes(*n)).ok()?, rest)
        }
    };
    let (header, data) = rest.split_at_checked(len)?;
    let header = std::str::from_utf8(header).ok()?;
    let dims: Vec<String> = shape.iter().map(ToString::to_string).collect();
    let wanted = format!("({})", dims.join(", "));
    if !header.contains("'<f4'")
        || !header.contains("'fortran_order': False")
        || !header.contains(&wanted)
    {
        return None;
    }
    let count: usize = shape.iter().product();
    let data = data.get(..count.checked_mul(4)?)?;
    Some(
        data.as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect(),
    )
}

/// The picture's size in pixels for at most 1024 patches, as
/// `get_image_size_for_seq` finds it: each side cut to a multiple of 16, or,
/// when that is too many patches, the largest scale that fits.
pub fn grid(height: usize, width: usize) -> (usize, usize) {
    const EPS: f64 = 1e-5;
    let (h, w) = (height as f64, width as f64);
    let max_py = (height / PATCH).max(1);
    let max_px = (width / PATCH).max(1);
    if max_py * max_px <= MAX_PATCHES {
        return (max_py * PATCH, max_px * PATCH);
    }
    let fit = |ratio: f64| {
        let side = |s: f64, most: usize| ((s * ratio / PATCH as f64).ceil() as usize).min(most);
        (side(h, max_py), side(w, max_px))
    };
    let (mut py, mut px) = fit(EPS);
    let (mut low, mut high) = (EPS, 1.0);
    while high - low >= EPS {
        let mid = (low + high) / 2.0;
        let (my, mx) = fit(mid);
        if my * mx > MAX_PATCHES {
            high = mid;
            continue;
        }
        low = mid;
        (py, px) = (my, mx);
        if my * mx == MAX_PATCHES {
            break;
        }
    }
    (py.max(1) * PATCH, px.max(1) * PATCH)
}

fn to_linear(c: u8) -> u16 {
    let c = f64::from(c);
    let v = if c <= 10.0 {
        c * 257.0 / 12.92
    } else {
        ((c + 14.025) / 269.025).powf(2.4) * 65535.0
    };
    v.round_ties_even().clamp(0.0, 65535.0) as u16
}

fn to_srgb(c: u16) -> u8 {
    let c = f64::from(c);
    let v = if c <= 205.0 {
        c * (12.92 / 257.0)
    } else {
        (c / 65535.0).powf(1.0 / 2.4) * 269.025 - 14.025
    };
    v.round_ties_even().clamp(0.0, 255.0) as u8
}

fn mks2013(x: f64) -> f64 {
    let x = x.abs();
    if x >= 2.5 {
        0.0
    } else if x >= 1.5 {
        (x - 2.5) * (x - 2.5) / -8.0
    } else if x >= 0.5 {
        (4.0 * x * x - 11.0 * x + 7.0) / 4.0
    } else {
        17.0 / 16.0 - 7.0 * x * x / 4.0
    }
}

/// libvips' `reducev` (`vertical`) or `reduceh` on 16-bit linear values,
/// with its fixed-point weights, so the picture is the one Hydra was made
/// with to the last bit.
fn reduce(
    src: &[u16],
    height: usize,
    width: usize,
    vertical: bool,
    shrink: f64,
) -> (Vec<u16>, usize, usize) {
    let n_in = if vertical { height } else { width };
    let n_out = ((n_in as f64 / shrink + 0.5).floor() as usize).max(1);
    let extra = n_out as f64 * shrink - n_in as f64;
    let points = (2.0 * (3.0 * shrink).round_ties_even() + 1.0) as usize;
    let off = (1.0 + extra) / 2.0 - 1.0;
    let pad = (points as f64 / 2.0).ceil() as i64 - 1;
    let tables: Vec<Vec<i64>> = (0..=64)
        .map(|t| {
            let half = f64::from(t) / 64.0 + points as f64 / 2.0 - 1.0;
            let c: Vec<f64> = (0..points)
                .map(|i| mks2013((i as f64 - half) / shrink))
                .collect();
            let sum: f64 = c.iter().sum();
            // Cut to whole numbers as libvips' `(short)` cast does.
            c.iter().map(|v| (v / sum * 4096.0) as i64).collect()
        })
        .collect();
    let (out_h, out_w) = if vertical {
        (n_out, width)
    } else {
        (height, n_out)
    };
    let mut out = vec![0_u16; out_h * out_w * 3];
    let last = n_in as i64 - 1;
    let at =
        |y: usize, x: usize, ch: usize| src.get((y * width + x) * 3 + ch).copied().unwrap_or(0);
    // libvips adds `shrink` per pixel, and how that sum rounds picks the
    // weights, so it is kept as a running sum.
    let mut y = 0.5 * shrink - 0.5 - off;
    for o in 0..n_out {
        if o > 0 {
            y += shrink;
        }
        let p = y as i64;
        let phase = (((y * 128.0) as i64 & 127) + 1) >> 1;
        let Some(weights) = tables.get(usize::try_from(phase).unwrap_or(0)) else {
            continue;
        };
        let rows: Vec<usize> = (0..points as i64)
            .map(|k| usize::try_from((p - pad + k).clamp(0, last)).unwrap_or(0))
            .collect();
        let across = if vertical { width } else { height };
        for a in 0..across {
            for ch in 0..3 {
                let acc: i64 = weights
                    .iter()
                    .zip(&rows)
                    .map(|(w, &r)| {
                        let v = if vertical { at(r, a, ch) } else { at(a, r, ch) };
                        w * i64::from(v)
                    })
                    .sum();
                let (yy, xx) = if vertical { (o, a) } else { (a, o) };
                if let Some(slot) = out.get_mut((yy * out_w + xx) * 3 + ch) {
                    *slot = ((acc + 2048) >> 12).clamp(0, 65535) as u16;
                }
            }
        }
    }
    (out, out_h, out_w)
}

/// The picture at the size [`grid`] gives, as Hydra makes it.
pub fn fitted(image: &RgbImage) -> RgbImage {
    let (h, w) = (image.height() as usize, image.width() as usize);
    let (th, tw) = grid(h, w);
    if (th, tw) == (h, w) {
        return image.clone();
    }
    let (vs, hs) = (h as f64 / th as f64, w as f64 / tw as f64);
    // Only a picture under 16 px a side grows, and one shrunk six times or
    // more first goes through `vips_shrink`: neither comes from a thumbnail,
    // so a plain resize does.
    if vs < 1.0 || hs < 1.0 || vs >= 6.0 || hs >= 6.0 {
        let (tw, th) = (
            u32::try_from(tw).unwrap_or(1),
            u32::try_from(th).unwrap_or(1),
        );
        return image::imageops::resize(image, tw, th, FilterType::CatmullRom);
    }
    let mut lin: Vec<u16> = image.as_raw().iter().map(|&c| to_linear(c)).collect();
    let (mut ch, mut cw) = (h, w);
    if vs > 1.0 {
        (lin, ch, cw) = reduce(&lin, ch, cw, true, vs);
    }
    if hs > 1.0 {
        (lin, ch, cw) = reduce(&lin, ch, cw, false, hs);
    }
    let pixels: Vec<u8> = lin.iter().map(|&c| to_srgb(c)).collect();
    let (cw, ch) = (
        u32::try_from(cw).unwrap_or(1),
        u32::try_from(ch).unwrap_or(1),
    );
    RgbImage::from_raw(cw, ch, pixels).unwrap_or_else(|| RgbImage::new(1, 1))
}

/// The weights of torch's bilinear resize with antialiasing, from `n_in`
/// to `n_out` values (`align_corners=False`).
fn smooth_weights(n_in: usize, n_out: usize) -> Vec<Vec<(usize, f64)>> {
    let scale = n_in as f64 / n_out as f64;
    let (support, invscale) = if scale >= 1.0 {
        (scale, 1.0 / scale)
    } else {
        (1.0, 1.0)
    };
    (0..n_out)
        .map(|i| {
            let center = scale * (i as f64 + 0.5);
            let from = ((center - support + 0.5) as i64).max(0) as usize;
            let to = ((center + support + 0.5) as i64).max(0) as usize;
            let to = to.min(n_in);
            let ws: Vec<(usize, f64)> = (from..to)
                .map(|j| {
                    (
                        j,
                        (1.0 - ((j as f64 - center + 0.5) * invscale).abs()).max(0.0),
                    )
                })
                .collect();
            let total: f64 = ws.iter().map(|(_, w)| w).sum();
            if total == 0.0 {
                Vec::new()
            } else {
                ws.into_iter().map(|(j, w)| (j, w / total)).collect()
            }
        })
        .collect()
}

/// The table of positions stretched to a grid of `gh` × `gw` patches,
/// row by row.
fn positions(table: &[f32], gh: usize, gw: usize) -> Vec<f32> {
    if (gh, gw) == (TABLE_SIDE, TABLE_SIDE) {
        return table.to_vec();
    }
    let rows: Vec<&[f32; WIDTH]> = table.as_chunks::<WIDTH>().0.iter().collect();
    // Across first, then down, as torch does.
    let across = smooth_weights(TABLE_SIDE, gw);
    let mut wide: Vec<Vec<f64>> = Vec::with_capacity(TABLE_SIDE * gw);
    for y in 0..TABLE_SIDE {
        for ws in &across {
            let mut acc = vec![0.0_f64; WIDTH];
            for &(j, w) in ws {
                for (a, s) in acc.iter_mut().zip(
                    rows.get(y * TABLE_SIDE + j)
                        .into_iter()
                        .flat_map(|r| r.iter()),
                ) {
                    *a += w * f64::from(*s);
                }
            }
            wide.push(acc);
        }
    }
    let down = smooth_weights(TABLE_SIDE, gh);
    let mut out = Vec::with_capacity(gh * gw * WIDTH);
    for ws in &down {
        for x in 0..gw {
            let mut acc = vec![0.0_f64; WIDTH];
            for &(j, w) in ws {
                for (a, s) in acc
                    .iter_mut()
                    .zip(wide.get(j * gw + x).map_or(&[][..], Vec::as_slice))
                {
                    *a += w * s;
                }
            }
            out.extend(acc.into_iter().map(|a| a as f32));
        }
    }
    out
}

/// The model's three inputs: the patches, their positions and which of the
/// 1024 places hold one.
fn tensors(image: &RgbImage, table: &[f32]) -> (Vec<f32>, Vec<f32>, Vec<bool>) {
    let picture = fitted(image);
    let w = picture.width() as usize;
    let gw = w / PATCH;
    let n = (picture.height() as usize / PATCH * gw).min(MAX_PATCHES);
    let lines: Vec<&[u8]> = picture.as_raw().chunks_exact(w * 3).collect();
    let mut patches = Vec::with_capacity(MAX_PATCHES * PATCH_VALUES);
    for k in 0..n {
        let (py, px) = (k / gw, k % gw);
        for r in 0..PATCH {
            let line = lines.get(py * PATCH + r).copied().unwrap_or(&[]);
            let part = line.iter().skip(px * PATCH * 3).take(PATCH * 3);
            patches.extend(part.map(|v| f32::from(*v) / 127.5 - 1.0));
        }
    }
    patches.resize(MAX_PATCHES * PATCH_VALUES, 0.0);
    let mut pos = positions(table, picture.height() as usize / PATCH, gw);
    pos.truncate(n * WIDTH);
    pos.resize(MAX_PATCHES * WIDTH, 0.0);
    let mut valid = vec![true; n];
    valid.resize(MAX_PATCHES, false);
    (patches, pos, valid)
}

/// What Hydra finds, best first: the tags at their threshold or above, and
/// the tags they imply, each with the best score of what implies it, as
/// Hydra's own "inherit" does.
fn chosen(labels: &Labels, scores: &[f32]) -> Vec<Found> {
    let mut on: HashMap<usize, f32> = scores
        .iter()
        .zip(&labels.thresholds)
        .enumerate()
        .filter(|(_, (s, t))| s >= t)
        .map(|(i, (s, _))| (i, *s))
        .collect();
    let mut todo: Vec<usize> = on.keys().copied().collect();
    while let Some(i) = todo.pop() {
        let score = on.get(&i).copied().unwrap_or(0.0);
        for &j in labels.implied.get(i).into_iter().flatten() {
            if on.get(&j).is_none_or(|s| *s < score) {
                on.insert(j, score);
                todo.push(j);
            }
        }
    }
    let mut found: Vec<Found> = on
        .into_iter()
        .filter_map(|(i, score)| {
            Some(Found {
                name: labels.names.get(i)?.clone(),
                kind: (*labels.kinds.get(i)?)?,
                score,
            })
        })
        .collect();
    found.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.name.cmp(&b.name))
    });
    found
}

/// What Hydra finds in `image`, with its list's implications.
pub fn find(
    rt: &mut Runtime,
    gpu: bool,
    image: &RgbImage,
) -> Result<(Vec<Found>, Rc<Labels>), String> {
    let labels = labels(rt, "hydra")?;
    let path = rt.file("hydra", "model.onnx")?;
    let (patches, pos, valid) = tensors(image, &labels.table);
    let max = i64::try_from(MAX_PATCHES).unwrap_or(0);
    let session = rt.session(&path, gpu)?;
    let output = session
        .run(inputs![
            "patches" => onnx::floats(&[1, max, 768], patches)?,
            "pos_embed" => onnx::floats(&[1, max, 1152], pos)?,
            "valid" => onnx::bools(&[1, max], valid)?,
        ])
        .map_err(|e| e.to_string())?;
    let value = output.get(output.keys().next().ok_or("unexpected model output")?);
    let (_, scores) = onnx::read_floats(value.ok_or("unexpected model output")?)?;
    if scores.len() != labels.names.len() {
        return Err(DAMAGED_MODEL.into());
    }
    Ok((chosen(&labels, scores), labels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_keeps_the_shape_in_whole_patches() {
        assert_eq!(grid(512, 512), (512, 512));
        assert_eq!(grid(512, 341), (512, 336));
        assert_eq!(grid(10, 700), (16, 688));
        // Too many patches: the largest scale that fits 1024.
        let (h, w) = grid(1200, 600);
        assert!((h / 16) * (w / 16) <= 1024, "{h}x{w}");
        assert!(h > w && h % 16 == 0 && w % 16 == 0);
    }

    #[test]
    fn colours_go_to_linear_light_and_back() {
        for c in 0..=255_u8 {
            assert_eq!(to_srgb(to_linear(c)), c);
        }
        assert_eq!(to_linear(255), 65535);
    }

    #[test]
    fn a_flat_picture_stays_flat_when_cut_to_whole_patches() {
        let image = RgbImage::from_pixel(341, 512, image::Rgb([200, 100, 50]));
        let out = fitted(&image);
        assert_eq!(out.dimensions(), (336, 512));
        assert!(out.pixels().all(|p| p.0 == [200, 100, 50]));
    }

    #[test]
    fn positions_are_the_table_on_a_grid_of_its_size_and_flat_stays_flat() {
        let table: Vec<f32> = (0..TABLE_SIDE * TABLE_SIDE * WIDTH)
            .map(|i| (i % 7) as f32)
            .collect();
        assert_eq!(positions(&table, 16, 16), table);
        let flat = vec![0.5_f32; TABLE_SIDE * TABLE_SIDE * WIDTH];
        let grown = positions(&flat, 32, 21);
        assert_eq!(grown.len(), 32 * 21 * WIDTH);
        assert!(grown.iter().all(|v| (v - 0.5).abs() < 1e-6));
    }

    #[test]
    fn reads_a_numpy_file_of_floats() {
        let header = "{'descr': '<f4', 'fortran_order': False, 'shape': (2, 3), }";
        let mut bytes = b"\x93NUMPY\x01\x00".to_vec();
        bytes.extend(u16::try_from(header.len()).unwrap().to_le_bytes());
        bytes.extend(header.as_bytes());
        for v in [1.0_f32, 2.0, 3.0, 4.0, 5.0, 6.0] {
            bytes.extend(v.to_le_bytes());
        }
        assert_eq!(
            npy_floats(&bytes, &[2, 3]),
            Some(vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0])
        );
        assert_eq!(npy_floats(&bytes, &[3, 2]), None);
        assert_eq!(npy_floats(&bytes[..20], &[2, 3]), None);
    }

    #[test]
    fn implied_tags_come_with_the_best_score_of_what_implies_them() {
        let labels = Labels {
            names: ["kirlia", "pokemon_(species)", "penis", "genitals", "rare"]
                .map(String::from)
                .to_vec(),
            kinds: vec![
                Some(Kind::Species),
                Some(Kind::Species),
                Some(Kind::General),
                Some(Kind::General),
                Some(Kind::General),
            ],
            thresholds: vec![0.5, 0.5, 0.5, 0.5, f32::INFINITY],
            implied: vec![vec![1], vec![], vec![3], vec![], vec![]],
            implies: HashMap::new(),
            table: Vec::new(),
        };
        let found = chosen(&labels, &[0.9, 0.2, 0.7, 0.1, 1.0]);
        let names: Vec<(&str, f32)> = found.iter().map(|f| (f.name.as_str(), f.score)).collect();
        assert_eq!(
            names,
            [
                ("kirlia", 0.9),
                ("pokemon_(species)", 0.9),
                ("genitals", 0.7),
                ("penis", 0.7)
            ]
        );
    }
}
