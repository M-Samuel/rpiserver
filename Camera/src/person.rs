//! Person check on a single picture, using a YOLOX object-detection model
//! run with tract (pure Rust). Used only when the camera reports an event.

use tract_onnx::prelude::*;

use crate::Res;

pub struct Detector {
    model: TypedRunnableModel<TypedModel>,
    size: usize,
}

impl Detector {
    /// `size` is the model's square input size (416 for YOLOX nano / tiny).
    pub fn load(path: &str, size: usize) -> Res<Self> {
        let model = tract_onnx::onnx()
            .model_for_path(path)?
            .with_input_fact(0, f32::fact([1, 3, size, size]).into())?
            .into_optimized()?
            .into_runnable()?;
        Ok(Detector { model, size })
    }

    /// Looks for people in the RGB picture. Returns the best confidence (0..1)
    /// and the outline of each person scoring at least `threshold`.
    ///
    /// The picture is checked whole and, when it is wide, also as two
    /// overlapping halves so that people far from the camera are large enough
    /// for the model to see.
    pub fn people(&self, rgb: &[u8], w: usize, h: usize, threshold: f32) -> Res<(f32, Vec<Found>)> {
        let mut all = Vec::new();
        let mut best = self.scan_region(rgb, w, h, 0, w, threshold, &mut all)?;
        if w > self.size * 2 {
            let part = w * 6 / 10;
            best = best.max(self.scan_region(rgb, w, h, 0, part, threshold, &mut all)?);
            best = best.max(self.scan_region(rgb, w, h, w - part, part, threshold, &mut all)?);
        }
        // The same person is found several times: keep the best outline of each.
        all.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut kept: Vec<Found> = Vec::new();
        for f in all {
            if kept.iter().all(|k| k.overlap(&f) < 0.4) {
                kept.push(f);
            }
        }
        Ok((best, kept))
    }

    /// Scans the vertical strip `[x0, x0 + rw)` of the picture.
    #[allow(clippy::too_many_arguments)]
    fn scan_region(
        &self,
        rgb: &[u8],
        w: usize,
        h: usize,
        x0: usize,
        rw: usize,
        threshold: f32,
        found: &mut Vec<Found>,
    ) -> Res<f32> {
        let s = self.size;
        // Letterbox: scale to fit, top-left aligned, grey padding; BGR, 0..255 (YOLOX convention).
        let scale = (s as f32 / rw as f32).min(s as f32 / h as f32);
        let (nw, nh) = (((rw as f32 * scale) as usize).min(s), ((h as f32 * scale) as usize).min(s));
        let mut input = tract_ndarray::Array4::<f32>::from_elem((1, 3, s, s), 114.0);
        let step = 1.0 / scale;
        for y in 0..nh {
            // Average a small block of source pixels per output pixel to limit aliasing.
            let sy0 = (y as f32 * step) as usize;
            let sy1 = (((y + 1) as f32 * step) as usize).clamp(sy0 + 1, h);
            for x in 0..nw {
                let sx0 = x0 + (x as f32 * step) as usize;
                let sx1 = (x0 + ((x + 1) as f32 * step) as usize).clamp(sx0 + 1, x0 + rw);
                let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
                let mut sy = sy0;
                while sy < sy1 {
                    let mut sx = sx0;
                    while sx < sx1 {
                        let i = (sy * w + sx) * 3;
                        r += rgb[i] as u32;
                        g += rgb[i + 1] as u32;
                        b += rgb[i + 2] as u32;
                        n += 1;
                        sx += 1;
                    }
                    sy += 1;
                }
                let n = n.max(1) as f32;
                input[[0, 0, y, x]] = b as f32 / n;
                input[[0, 1, y, x]] = g as f32 / n;
                input[[0, 2, y, x]] = r as f32 / n;
            }
        }
        let out = self.model.run(tvec!(Tensor::from(input).into()))?;
        let out = out[0].to_array_view::<f32>()?;
        // Rows are [x, y, w, h, objectness, class scores...]; class 0 is "person".
        // They cover three grids (cells of 8, 16 and 32 pixels), row by row;
        // x, y are offsets within the cell and w, h are logarithms, in cells.
        let mut best = 0f32;
        let mut i = 0;
        for stride in [8usize, 16, 32] {
            let cells = s / stride;
            for gy in 0..cells {
                for gx in 0..cells {
                    let score = out[[0, i, 4]] * out[[0, i, 5]];
                    best = best.max(score);
                    if score >= threshold {
                        let st = stride as f32;
                        let cx = (out[[0, i, 0]] + gx as f32) * st;
                        let cy = (out[[0, i, 1]] + gy as f32) * st;
                        let (bw, bh) = (out[[0, i, 2]].exp() * st, out[[0, i, 3]].exp() * st);
                        // Back from model pixels to picture pixels.
                        let px = |v: f32, max: usize| (v / scale).clamp(0.0, max as f32) as usize;
                        found.push(Found {
                            x0: (x0 + px(cx - bw / 2.0, rw)).min(w),
                            y0: px(cy - bh / 2.0, h),
                            x1: (x0 + px(cx + bw / 2.0, rw)).min(w),
                            y1: px(cy + bh / 2.0, h),
                            score,
                        });
                    }
                    i += 1;
                }
            }
        }
        Ok(best)
    }
}

/// A person found in the picture: corners of the outline, in pixels.
#[derive(Clone, Copy, Debug)]
pub struct Found {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
    pub score: f32,
}

impl Found {
    /// Shared area as a fraction of the smaller of the two outlines.
    fn overlap(&self, o: &Found) -> f32 {
        let w = self.x1.min(o.x1).saturating_sub(self.x0.max(o.x0));
        let h = self.y1.min(o.y1).saturating_sub(self.y0.max(o.y0));
        let area = |f: &Found| ((f.x1 - f.x0) * (f.y1 - f.y0)).max(1);
        (w * h) as f32 / area(self).min(area(o)) as f32
    }

    /// Draws a half-transparent outline on an RGB picture.
    pub fn draw(&self, rgb: &mut [u8], w: usize, h: usize) {
        const COLOUR: [u8; 3] = [255, 221, 0];
        let t = (w / 320).max(2); // line thickness
        let (x0, y0) = (self.x0.saturating_sub(t), self.y0.saturating_sub(t));
        let (x1, y1) = ((self.x1 + t).min(w), (self.y1 + t).min(h));
        for y in y0..y1 {
            for x in x0..x1 {
                let edge = x < x0 + t || x + t >= x1 || y < y0 + t || y + t >= y1;
                if edge {
                    // Half transparent: the picture stays visible through the line.
                    for (px, c) in rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].iter_mut().zip(COLOUR) {
                        *px = ((*px as u16 + c as u16) / 2) as u8;
                    }
                }
            }
        }
    }
}
