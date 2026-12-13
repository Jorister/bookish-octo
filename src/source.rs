//! CPU-side synthetic frame generator.
//!
//! Exists so the whole BGRA -> NV12 -> encode -> ring -> MP4 path can be
//! exercised without a game, a display, or the user's attention. Motion and
//! colour changes are deliberate: a static pattern would not stress the encoder
//! realistically.
//!
//! The inner loop is written to be cheap (lookup tables + rectangle fills, no
//! transcendental math per pixel) so a headless run is not dominated by the
//! generator rather than the encoder.

const GRADIENT: usize = 256;

pub struct SyntheticSource {
    pub width: u32,
    pub height: u32,
    buf: Vec<u8>,
    frame: u64,
    /// Precomputed colour ramp so the gradient costs one table lookup.
    ramp: [[u8; 4]; GRADIENT],
}

impl SyntheticSource {
    pub fn new(width: u32, height: u32) -> Self {
        let mut ramp = [[0u8; 4]; GRADIENT];
        for (g, px) in ramp.iter_mut().enumerate() {
            let g = g as u8;
            // BGRA
            px[0] = (g as u16 * 3 / 4) as u8;
            px[1] = 255 - g;
            px[2] = g;
            px[3] = 255;
        }
        Self {
            width,
            height,
            buf: vec![0u8; (width * height * 4) as usize],
            frame: 0,
            ramp,
        }
    }

    pub fn row_pitch(&self) -> u32 {
        self.width * 4
    }

    pub fn frames(&self) -> u64 {
        self.frame
    }

    fn fill_rect(&mut self, x0: usize, y0: usize, w: usize, h: usize, px: [u8; 4]) {
        let fw = self.width as usize;
        let fh = self.height as usize;
        let x1 = (x0 + w).min(fw);
        let y1 = (y0 + h).min(fh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0..y1 {
            let row = y * fw * 4;
            for x in x0..x1 {
                let i = row + x * 4;
                self.buf[i..i + 4].copy_from_slice(&px);
            }
        }
    }

    /// Render the next frame into the internal BGRA buffer.
    pub fn advance(&mut self) -> &[u8] {
        let w = self.width as usize;
        let h = self.height as usize;
        let t = self.frame as usize;
        let phase = (t * 6) % GRADIENT;

        // Diagonal scrolling gradient: row y is just the ramp rotated by
        // (y + phase).
        for y in 0..h {
            let off = (y + phase) & (GRADIENT - 1);
            let row = y * w * 4;
            let mut r = [0u8; GRADIENT * 4];
            for x in 0..GRADIENT {
                let px = self.ramp[(x + off) & (GRADIENT - 1)];
                r[x * 4..x * 4 + 4].copy_from_slice(&px);
            }
            let dst = &mut self.buf[row..row + w * 4];
            let mut x = 0;
            while x < w {
                let n = GRADIENT.min(w - x);
                dst[x * 4..(x + n) * 4].copy_from_slice(&r[..n * 4]);
                x += n;
            }
        }

        // Four solid bars sweeping across the frame.
        let bar_w = (w / 24).max(8);
        let span = w + bar_w * 4;
        let pos = (t * 12) % span;
        for (k, colour) in [
            (0usize, [40u8, 40, 255, 255]), // red   (BGRA)
            (1, [40, 255, 40, 255]),        // green
            (2, [255, 40, 40, 255]),        // blue
            (3, [40, 220, 255, 255]),       // yellow
        ] {
            let start = pos.saturating_sub(k * bar_w);
            if start < w {
                self.fill_rect(start, 0, bar_w, h, colour);
            }
        }

        // Moving white square: guarantees real motion for the encoder.
        let cx = w / 2 + ((w / 3) as f32 * (t as f32 * 0.03).cos()) as usize;
        let cy = h / 2 + ((h / 3) as f32 * (t as f32 * 0.05).sin()) as usize;
        let half = 80;
        self.fill_rect(
            cx.saturating_sub(half),
            cy.saturating_sub(half),
            half * 2,
            half * 2,
            [240, 240, 240, 255],
        );

        // Frame counter strip, top-left: lets us eyeball sample ordering.
        for bit in 0..8 {
            let v = if (t >> bit) & 1 == 1 { 255 } else { 16 };
            self.fill_rect(bit * 24, 0, 24, 24, [v, v, v, 255]);
        }

        self.frame += 1;
        &self.buf
    }
}
