//! Faces (M5): found and described on the NAS, never sent anywhere. Two small ONNX models run
//! in process with tract (pure Rust, no JIT: the unit's MemoryDenyWriteExecute holds):
//! - YuNet (OpenCV Zoo, MIT): the faces of a picture with five landmarks each;
//! - SFace (OpenCV Zoo, Apache-2.0): a 128-number description of a face aligned on those
//!   landmarks; two descriptions of the same person are close (cosine similarity).
//!
//! The models are downloaded by rynasd when an administrator turns faces on (like the map);
//! the picture is the photo's preview (upright, 1440 px on its short side).

use std::path::Path;

use tract_onnx::prelude::*;

/// YuNet's input side.
pub const DET_SIDE: usize = 640;
/// SFace's input side.
pub const REC_SIDE: usize = 112;
/// Length of a description.
pub const DIM: usize = 128;
/// Faces less sure than this are left out.
pub const MIN_SCORE: f32 = 0.8;
/// Faces smaller than this (pixels of the preview, the shorter side of the box) are left out:
/// too few pixels to tell people apart.
pub const MIN_FACE: f32 = 36.0;
const NMS_IOU: f32 = 0.3;
/// Most faces kept in one picture.
const MAX_FACES: usize = 50;

type Plan = std::sync::Arc<TypedRunnableModel>;

/// The two models, loaded once.
pub struct Models {
    det: Plan,
    /// YuNet's outputs by name (cls_8 … kps_32), as indices into its output list.
    det_out: Vec<(String, usize)>,
    rec: Plan,
}

/// A face found in a picture of `w`×`h` pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    pub score: f32,
    /// x, y, width, height in pixels of the picture.
    pub bbox: [f32; 4],
    /// Right eye, left eye, nose, right and left mouth corners (as seen in the picture: the
    /// "right eye" is the person's, on the picture's left).
    pub landmarks: [[f32; 2]; 5],
    /// L2-normalised description.
    pub embedding: Vec<f32>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Models {
    pub fn load(det: &Path, rec: &Path) -> Result<Models, String> {
        let dm = tract_onnx::onnx()
            .model_for_path(det)
            .map_err(err)?
            .with_input_fact(0, f32::fact([1, 3, DET_SIDE, DET_SIDE]).into())
            .map_err(err)?;
        // the ONNX output names (cls_8 … kps_32) are the outlets' labels; without them, the
        // order the model declares
        const ORDER: [&str; 12] = ["cls_8", "cls_16", "cls_32", "obj_8", "obj_16", "obj_32", "bbox_8", "bbox_16", "bbox_32", "kps_8", "kps_16", "kps_32"];
        let outlets = dm.output_outlets().map_err(err)?.to_vec();
        let mut names: Vec<String> = outlets.iter().map(|o| dm.outlet_label(*o).unwrap_or_default().to_string()).collect();
        if !ORDER.iter().all(|n| names.iter().any(|x| x == n)) && names.len() == ORDER.len() {
            names = ORDER.iter().map(|n| n.to_string()).collect();
        }
        let det_out = names.into_iter().enumerate().map(|(i, n)| (n, i)).collect();
        let det = dm.into_optimized().map_err(err)?.into_runnable().map_err(err)?;
        let rec = tract_onnx::onnx()
            .model_for_path(rec)
            .map_err(err)?
            .with_input_fact(0, f32::fact([1, 3, REC_SIDE, REC_SIDE]).into())
            .map_err(err)?
            .into_optimized()
            .map_err(err)?
            .into_runnable()
            .map_err(err)?;
        Ok(Models { det, det_out, rec })
    }

    fn out<'a>(&self, res: &'a TVec<TValue>, name: &str) -> Result<&'a [f32], String> {
        let i = self.det_out.iter().find(|(n, _)| n == name || n.starts_with(&format!("{name}_")) || n.ends_with(&format!("/{name}"))).map(|(_, i)| *i);
        let i = i.ok_or_else(|| format!("YuNet has no output {name} ({:?})", self.det_out.iter().map(|x| &x.0).collect::<Vec<_>>()))?;
        res[i].to_plain_array_view::<f32>().map_err(err)?.to_slice().ok_or_else(|| "YuNet's output is not contiguous".to_string())
    }

    /// The faces of an RGB picture (`rgb`: `w`×`h`×3), each described.
    pub fn faces(&self, rgb: &[u8], w: usize, h: usize) -> Result<Vec<Face>, String> {
        if rgb.len() != w * h * 3 || w == 0 || h == 0 {
            return Err("bad picture".into());
        }
        // fit into the square, top left, BGR 0–255 as OpenCV feeds YuNet
        let scale = (DET_SIDE as f32 / w as f32).min(DET_SIDE as f32 / h as f32);
        let (sw, sh) = (((w as f32 * scale).round() as usize).clamp(1, DET_SIDE), ((h as f32 * scale).round() as usize).clamp(1, DET_SIDE));
        let small = resize(rgb, w, h, sw, sh);
        let plane = DET_SIDE * DET_SIDE;
        let mut input = vec![0f32; 3 * plane];
        for y in 0..sh {
            for x in 0..sw {
                let s = (y * sw + x) * 3;
                let d = y * DET_SIDE + x;
                input[d] = f32::from(small[s + 2]);
                input[plane + d] = f32::from(small[s + 1]);
                input[2 * plane + d] = f32::from(small[s]);
            }
        }
        let t: Tensor = tract_ndarray::Array4::from_shape_vec((1, 3, DET_SIDE, DET_SIDE), input).map_err(err)?.into();
        let res = self.det.run(tvec!(t.into())).map_err(err)?;
        let mut found = Vec::new();
        for stride in [8usize, 16, 32] {
            let (cls, obj) = (self.out(&res, &format!("cls_{stride}"))?, self.out(&res, &format!("obj_{stride}"))?);
            let (bbox, kps) = (self.out(&res, &format!("bbox_{stride}"))?, self.out(&res, &format!("kps_{stride}"))?);
            let cols = DET_SIDE / stride;
            let n = cols * cols;
            if cls.len() < n || obj.len() < n || bbox.len() < 4 * n || kps.len() < 10 * n {
                return Err("YuNet's outputs are not the expected size".into());
            }
            let s = stride as f32;
            for i in 0..n {
                let score = (cls[i].clamp(0.0, 1.0) * obj[i].clamp(0.0, 1.0)).sqrt();
                if score < MIN_SCORE {
                    continue;
                }
                let (r, c) = ((i / cols) as f32, (i % cols) as f32);
                let (cx, cy) = ((c + bbox[4 * i]) * s, (r + bbox[4 * i + 1]) * s);
                let (bw, bh) = (bbox[4 * i + 2].exp() * s, bbox[4 * i + 3].exp() * s);
                let mut lm = [[0f32; 2]; 5];
                for (k, p) in lm.iter_mut().enumerate() {
                    *p = [(kps[10 * i + 2 * k] + c) * s / scale, (kps[10 * i + 2 * k + 1] + r) * s / scale];
                }
                found.push(Face { score, bbox: [(cx - bw / 2.0) / scale, (cy - bh / 2.0) / scale, bw / scale, bh / scale], landmarks: lm, embedding: Vec::new() });
            }
        }
        let mut faces = nms(found);
        faces.retain(|f| f.bbox[2].min(f.bbox[3]) >= MIN_FACE);
        faces.truncate(MAX_FACES);
        for f in &mut faces {
            f.embedding = self.describe(rgb, w, h, &f.landmarks)?;
        }
        Ok(faces)
    }

    /// The description of the face whose landmarks are `lm`.
    pub fn describe(&self, rgb: &[u8], w: usize, h: usize, lm: &[[f32; 2]; 5]) -> Result<Vec<f32>, String> {
        let crop = align(rgb, w, h, lm);
        let plane = REC_SIDE * REC_SIDE;
        let mut input = vec![0f32; 3 * plane];
        for i in 0..plane {
            for ch in 0..3 {
                input[ch * plane + i] = f32::from(crop[i * 3 + ch]);
            }
        }
        let t: Tensor = tract_ndarray::Array4::from_shape_vec((1, 3, REC_SIDE, REC_SIDE), input).map_err(err)?.into();
        let res = self.rec.run(tvec!(t.into())).map_err(err)?;
        let mut v: Vec<f32> = res[0].to_plain_array_view::<f32>().map_err(err)?.iter().copied().collect();
        if v.len() != DIM {
            return Err(format!("SFace gave {} numbers", v.len()));
        }
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        v.iter_mut().for_each(|x| *x /= n);
        Ok(v)
    }
}

/// Cosine similarity of two normalised descriptions.
pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x2, y2) = ((a[0] + a[2]).min(b[0] + b[2]), (a[1] + a[3]).min(b[1] + b[3]));
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    inter / (a[2] * a[3] + b[2] * b[3] - inter).max(1e-6)
}

fn nms(mut v: Vec<Face>) -> Vec<Face> {
    v.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Face> = Vec::new();
    for f in v {
        if keep.iter().all(|k| iou(&k.bbox, &f.bbox) < NMS_IOU) {
            keep.push(f);
        }
    }
    keep
}

/// Bilinear resize of an RGB picture (detection input: quality matters little).
pub fn resize(rgb: &[u8], w: usize, h: usize, nw: usize, nh: usize) -> Vec<u8> {
    let mut out = vec![0u8; nw * nh * 3];
    let (sx, sy) = (w as f32 / nw as f32, h as f32 / nh as f32);
    for y in 0..nh {
        for x in 0..nw {
            let p = sample(rgb, w, h, (x as f32 + 0.5) * sx - 0.5, (y as f32 + 0.5) * sy - 0.5);
            out[(y * nw + x) * 3..][..3].copy_from_slice(&p);
        }
    }
    out
}

fn sample(rgb: &[u8], w: usize, h: usize, x: f32, y: f32) -> [u8; 3] {
    let (x, y) = (x.clamp(0.0, (w - 1) as f32), y.clamp(0.0, (h - 1) as f32));
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let px = |xx: usize, yy: usize, c: usize| f32::from(rgb[(yy * w + xx) * 3 + c]);
    let mut o = [0u8; 3];
    for (c, v) in o.iter_mut().enumerate() {
        let top = px(x0, y0, c) * (1.0 - fx) + px(x1, y0, c) * fx;
        let bot = px(x0, y1, c) * (1.0 - fx) + px(x1, y1, c) * fx;
        *v = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    o
}

/// Where SFace (as ArcFace) expects the five landmarks in its 112×112 input.
const TEMPLATE: [[f32; 2]; 5] = [[38.2946, 51.6963], [73.5318, 51.5014], [56.0252, 71.7366], [41.5493, 92.3655], [70.7299, 92.2041]];

/// The similarity transform (scale, rotation, shift) that best takes `src` onto `dst`
/// (Umeyama, no reflection): `[a, -b, tx; b, a, ty]` as (a, b, tx, ty).
pub fn similarity_transform(src: &[[f32; 2]; 5], dst: &[[f32; 2]; 5]) -> (f32, f32, f32, f32) {
    let n = src.len() as f32;
    let mean = |p: &[[f32; 2]; 5]| p.iter().fold([0.0, 0.0], |m, q| [m[0] + q[0] / n, m[1] + q[1] / n]);
    let (ms, md) = (mean(src), mean(dst));
    let (mut sxx, mut sab, mut var) = (0f32, 0f32, 0f32);
    for (s, d) in src.iter().zip(dst) {
        let (sx, sy) = (s[0] - ms[0], s[1] - ms[1]);
        let (dx, dy) = (d[0] - md[0], d[1] - md[1]);
        sxx += sx * dx + sy * dy;
        sab += sx * dy - sy * dx;
        var += sx * sx + sy * sy;
    }
    let var = var.max(1e-6);
    let (a, b) = (sxx / var, sab / var);
    let tx = md[0] - (a * ms[0] - b * ms[1]);
    let ty = md[1] - (b * ms[0] + a * ms[1]);
    (a, b, tx, ty)
}

/// The face aligned into SFace's 112×112 input (RGB).
pub fn align(rgb: &[u8], w: usize, h: usize, lm: &[[f32; 2]; 5]) -> Vec<u8> {
    let (a, b, tx, ty) = similarity_transform(lm, &TEMPLATE);
    // inverse: from the crop's pixel back to the picture
    let det = (a * a + b * b).max(1e-9);
    let mut out = vec![0u8; REC_SIDE * REC_SIDE * 3];
    for y in 0..REC_SIDE {
        for x in 0..REC_SIDE {
            let (u, v) = (x as f32 - tx, y as f32 - ty);
            let sx = (a * u + b * v) / det;
            let sy = (-b * u + a * v) / det;
            let p = sample(rgb, w, h, sx, sy);
            out[(y * REC_SIDE + x) * 3..][..3].copy_from_slice(&p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_and_overlap() {
        // the template itself, scaled by 2 and shifted: the transform undoes it
        let src = TEMPLATE.map(|p| [p[0] * 2.0 + 10.0, p[1] * 2.0 + 20.0]);
        let (a, b, tx, ty) = similarity_transform(&src, &TEMPLATE);
        assert!((a - 0.5).abs() < 1e-4 && b.abs() < 1e-4, "{a} {b}");
        assert!((tx + 5.0).abs() < 1e-3 && (ty + 10.0).abs() < 1e-3, "{tx} {ty}");
        assert!((iou(&[0.0, 0.0, 10.0, 10.0], &[5.0, 0.0, 10.0, 10.0]) - 1.0 / 3.0).abs() < 1e-5);
        let f = |s: f32, x: f32| Face { score: s, bbox: [x, 0.0, 10.0, 10.0], landmarks: [[0.0; 2]; 5], embedding: vec![] };
        let kept = nms(vec![f(0.9, 0.0), f(0.95, 1.0), f(0.85, 50.0)]);
        assert_eq!(kept.iter().map(|k| k.score).collect::<Vec<_>>(), [0.95, 0.85]);
        assert!((similarity(&[0.6, 0.8], &[0.6, 0.8]) - 1.0).abs() < 1e-6);
    }
}
