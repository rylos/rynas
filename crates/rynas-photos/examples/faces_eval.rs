//! Measures the face models on labelled photos (not part of the plugin):
//!   faces_eval <yunet.onnx> <sface.onnx> <sample.json> <image root>
//! sample.json: [{person, folder, filename, bbox: {top_left: {x, y}, bottom_right: {x, y}}}],
//! a picture being `<image root><folder>/<filename>`
//! (normalised boxes, as another photo application keeps them). Each picture is decoded and
//! fitted like the plugin's preview; a labelled box is matched to the face found that overlaps
//! it most. Prints the time per picture, how many labelled faces were found, the similarity of
//! same-person and other-person pairs, and how a greedy clustering at several thresholds
//! groups them.

use std::collections::HashMap;
use std::time::Instant;

use rynas_photos::faces::{self, Models};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() != 5 {
        eprintln!("usage: faces_eval <yunet.onnx> <sface.onnx> <sample.json> <image root>");
        std::process::exit(2);
    }
    let t0 = Instant::now();
    let m = Models::load(a[1].as_ref(), a[2].as_ref()).expect("models");
    eprintln!("models loaded in {:?}", t0.elapsed());
    let sample: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&a[3]).unwrap()).unwrap();
    let mut by_file: HashMap<String, Vec<&serde_json::Value>> = HashMap::new();
    for s in &sample {
        by_file.entry(format!("{}{}/{}", a[4], s["folder"].as_str().unwrap(), s["filename"].as_str().unwrap())).or_default().push(s);
    }
    let (mut labelled, mut matched, mut pictures, mut total_faces) = (0, 0, 0, 0);
    let mut spent = std::time::Duration::ZERO;
    let mut got: Vec<(String, Vec<f32>)> = Vec::new();
    let mut files: Vec<_> = by_file.into_iter().collect();
    files.sort_by(|x, y| x.0.cmp(&y.0));
    for (path, labels) in files {
        labelled += labels.len();
        let Ok(data) = std::fs::read(&path) else { continue };
        if !path.to_lowercase().ends_with(".jpg") && !path.to_lowercase().ends_with(".jpeg") {
            continue;
        }
        let mut d = jpeg_decoder::Decoder::new(&data[..]);
        let Ok(()) = d.read_info() else { continue };
        let info = d.info().unwrap();
        let short = info.width.min(info.height);
        if short > 2880 {
            let _ = d.scale(info.width / 2, info.height / 2);
        }
        let Ok(px) = d.decode() else { continue };
        let info = d.info().unwrap();
        let (w, h) = (info.width as usize, info.height as usize);
        let rgb: Vec<u8> = match info.pixel_format {
            jpeg_decoder::PixelFormat::RGB24 => px,
            jpeg_decoder::PixelFormat::L8 => px.iter().flat_map(|v| [*v, *v, *v]).collect(),
            _ => continue,
        };
        let s = 1440.0 / w.min(h) as f32;
        let (pw, ph) = if s < 1.0 { ((w as f32 * s) as usize, (h as f32 * s) as usize) } else { (w, h) };
        let rgb = if (pw, ph) != (w, h) { faces::resize(&rgb, w, h, pw, ph) } else { rgb };
        let t = Instant::now();
        let found = match m.faces(&rgb, pw, ph) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("{path}: {e}");
                continue;
            }
        };
        spent += t.elapsed();
        pictures += 1;
        total_faces += found.len();
        for l in labels {
            let b = &l["bbox"];
            let (x1, y1) = (b["top_left"]["x"].as_f64().unwrap() as f32 * pw as f32, b["top_left"]["y"].as_f64().unwrap() as f32 * ph as f32);
            let (x2, y2) = (b["bottom_right"]["x"].as_f64().unwrap() as f32 * pw as f32, b["bottom_right"]["y"].as_f64().unwrap() as f32 * ph as f32);
            let lb = [x1, y1, x2 - x1, y2 - y1];
            let best = found.iter().map(|f| (overlap(&f.bbox, &lb), f)).filter(|(o, _)| *o > 0.3).max_by(|p, q| p.0.total_cmp(&q.0));
            if let Some((_, f)) = best {
                matched += 1;
                got.push((l["person"].as_str().unwrap().to_string(), f.embedding.clone()));
            }
        }
    }
    println!("pictures {pictures}, faces found {total_faces}, {:.0} ms per picture", spent.as_secs_f64() * 1000.0 / pictures.max(1) as f64);
    println!("labelled faces {labelled}, matched {matched}");
    let (mut same, mut other) = (Vec::new(), Vec::new());
    for i in 0..got.len() {
        for j in i + 1..got.len() {
            let s = faces::similarity(&got[i].1, &got[j].1);
            if got[i].0 == got[j].0 { same.push(s) } else { other.push(s) }
        }
    }
    let pct = |v: &mut Vec<f32>, p: f32| {
        v.sort_by(|x, y| x.total_cmp(y));
        v[((v.len() as f32 - 1.0) * p) as usize]
    };
    println!("same person: median {:.3}, 10th pct {:.3}", pct(&mut same, 0.5), pct(&mut same, 0.1));
    println!("other people: median {:.3}, 99th pct {:.3}", pct(&mut other, 0.5), pct(&mut other, 0.99));
    for t in [0.30f32, 0.35, 0.40, 0.45, 0.50] {
        let tp = same.iter().filter(|s| **s >= t).count() as f32 / same.len() as f32;
        let fp = other.iter().filter(|s| **s >= t).count() as f32 / other.len() as f32;
        // greedy clustering: each face joins the most similar cluster (its mean) at or above t
        let mut clusters: Vec<(Vec<f32>, Vec<usize>)> = Vec::new();
        for (i, (_, e)) in got.iter().enumerate() {
            let best = clusters.iter_mut().map(|c| (faces::similarity(&norm(&c.0), e), c)).filter(|(s, _)| *s >= t).max_by(|p, q| p.0.total_cmp(&q.0));
            match best {
                Some((_, c)) => {
                    c.0.iter_mut().zip(e).for_each(|(a, b)| *a += b);
                    c.1.push(i);
                }
                None => clusters.push((e.clone(), vec![i])),
            }
        }
        let big: Vec<_> = clusters.iter().filter(|c| c.1.len() >= 3).collect();
        let in_big: usize = big.iter().map(|c| c.1.len()).sum();
        let pure: usize = big
            .iter()
            .map(|c| {
                let mut n: HashMap<&str, usize> = HashMap::new();
                c.1.iter().for_each(|i| *n.entry(got[*i].0.as_str()).or_default() += 1);
                n.values().copied().max().unwrap_or(0)
            })
            .sum();
        println!(
            "t={t:.2}: pairs same {:.1}% kept, other {:.2}% wrongly joined; clusters ≥3: {}, faces in them {in_big}/{}, purity {:.1}%",
            tp * 100.0,
            fp * 100.0,
            big.len(),
            got.len(),
            pure as f32 * 100.0 / in_big.max(1) as f32
        );
    }
}

fn norm(v: &[f32]) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter().map(|x| x / n).collect()
}

fn overlap(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x2, y2) = ((a[0] + a[2]).min(b[0] + b[2]), (a[1] + a[3]).min(b[1] + b[3]));
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    inter / (a[2] * a[3] + b[2] * b[3] - inter).max(1e-6)
}
