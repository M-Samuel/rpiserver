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

    /// Confidence (0..1) that the RGB picture contains a person.
    ///
    /// The picture is checked whole and, when it is wide, also as two
    /// overlapping halves so that people far from the camera are large enough
    /// for the model to see.
    pub fn person_score(&self, rgb: &[u8], w: usize, h: usize) -> Res<f32> {
        let mut best = self.score_region(rgb, w, h, 0, w)?;
        if w > self.size * 2 {
            let part = w * 6 / 10;
            best = best.max(self.score_region(rgb, w, h, 0, part)?);
            best = best.max(self.score_region(rgb, w, h, w - part, part)?);
        }
        Ok(best)
    }

    /// Scores the vertical strip `[x0, x0 + rw)` of the picture.
    fn score_region(&self, rgb: &[u8], w: usize, h: usize, x0: usize, rw: usize) -> Res<f32> {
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
        let rows = out.shape()[1];
        let mut best = 0f32;
        for i in 0..rows {
            best = best.max(out[[0, i, 4]] * out[[0, i, 5]]);
        }
        Ok(best)
    }
}
