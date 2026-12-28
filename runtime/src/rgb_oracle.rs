//! Diagnostic for the explicit rotating three-bar test source.
use crate::control::Result;
use sdl3::{
    pixels::{Color, PixelFormat},
    rect::Rect,
    render::{Canvas, FRect, RenderTarget},
};
use std::time::{Duration, Instant};

const OVERLAY_TIME: Duration = Duration::from_millis(1200);
const CLEAR_TIME: Duration = Duration::from_secs(10);
const MARKER_TIME: Duration = Duration::from_secs(8);
const SAMPLE_GAP: Duration = Duration::from_secs(2);
const LABELS: [&str; 3] = ["RGB", "GBR", "BRG"];

#[derive(Debug, PartialEq, Eq)]
enum Pixel {
    Red,
    Green,
    Blue,
    Magenta,
    Other,
}

fn classify(rgb: &[u8]) -> Pixel {
    match *rgb {
        [r, g, b] if r > 130 && b > 130 && g < 100 => Pixel::Magenta,
        [r, g, b] if r > g.saturating_add(55) && r > b.saturating_add(55) => Pixel::Red,
        [r, g, b] if g > r.saturating_add(55) && g > b.saturating_add(55) => Pixel::Green,
        [r, g, b] if b > r.saturating_add(55) && b > g.saturating_add(55) => Pixel::Blue,
        _ => Pixel::Other,
    }
}

fn pixel(canvas: &Canvas<impl RenderTarget>, x: i32, y: i32) -> Result<Pixel> {
    let rgb = canvas
        .read_pixels(Rect::new(x, y, 1, 1))
        .and_then(|surface| surface.convert_format(PixelFormat::RGB24))
        .map_err(|error| format!("RGB verification: SDL readback failed: {error}"))?;
    Ok(rgb.with_lock(|rgb| classify(&rgb[..3])))
}

#[derive(Default)]
struct Sequence {
    last: Option<usize>,
    run: usize,
}

impl Sequence {
    fn observe(&mut self, marker: usize) -> bool {
        if self.last == Some(marker) {
            return false;
        }
        self.run = if self.last.is_some_and(|last| (last + 1) % 3 == marker) {
            self.run.saturating_add(1)
        } else {
            1
        };
        self.last = Some(marker);
        true
    }
}

pub struct Oracle {
    first: Option<Instant>,
    last_sample: Option<Instant>,
    overlay_start: Option<Instant>,
    overlay_removed: Option<Instant>,
    during: Sequence,
    pre: Sequence,
    post: Sequence,
    completed: bool,
}

impl Oracle {
    pub fn new() -> Self {
        Self {
            first: None,
            last_sample: None,
            overlay_start: None,
            overlay_removed: None,
            during: Sequence::default(),
            pre: Sequence::default(),
            post: Sequence::default(),
            completed: false,
        }
    }

    pub fn complete(&self) -> bool {
        self.completed
    }

    pub fn check_deadline(&self) -> Result<()> {
        if self.completed {
            return Ok(());
        }
        if self
            .last_sample
            .is_some_and(|at| at.elapsed() >= SAMPLE_GAP)
        {
            return Err("RGB verification: decoded video stopped during marker sampling".into());
        }
        if self.overlay_start.is_none() && self.first.is_some_and(|at| at.elapsed() >= MARKER_TIME)
        {
            return Err("RGB verification: expected rotating RGB / GBR / BRG bars were not observed before the overlay".into());
        }
        if self
            .overlay_removed
            .is_some_and(|at| at.elapsed() >= CLEAR_TIME + MARKER_TIME)
        {
            return Err(
                "RGB verification: expected rotating bars did not resume after overlay removal"
                    .into(),
            );
        }
        Ok(())
    }

    /// Observe the renderer after the decoded texture is copied, but before any
    /// local drawing or the swap. Returns true when this presentation completes the test.
    pub fn draw(&mut self, canvas: &mut Canvas<impl RenderTarget>) -> Result<bool> {
        if self.completed {
            return Ok(false);
        }
        self.check_deadline()?;
        let now = Instant::now();
        let first = *self.first.get_or_insert(now);
        self.last_sample = Some(now);
        let (width, height) = canvas.output_size()?;
        if width < 16 || height < 16 {
            return Err("RGB verification: renderer drawable is too small".into());
        }
        let x = [width * 36 / 100, width / 2, width * 64 / 100].map(|x| x as i32);
        let y = (height * 52 / 100) as i32;
        let rgb = [
            pixel(canvas, x[0], y)?,
            pixel(canvas, x[1], y)?,
            pixel(canvas, x[2], y)?,
        ];
        if rgb.contains(&Pixel::Magenta) {
            return Err("RGB verification: local-only magenta appeared in decoded content".into());
        }
        let marker = match rgb {
            [Pixel::Red, Pixel::Green, Pixel::Blue] => Some(0),
            [Pixel::Green, Pixel::Blue, Pixel::Red] => Some(1),
            [Pixel::Blue, Pixel::Red, Pixel::Green] => Some(2),
            _ => None,
        };
        let elapsed = now.duration_since(first).as_millis();
        if self
            .overlay_start
            .is_some_and(|start| now.duration_since(start) >= OVERLAY_TIME)
            && self.overlay_removed.is_none()
        {
            self.overlay_removed = Some(now);
            println!("[rgb] Local overlay removed at {elapsed} ms; watching for feedback");
        }

        let (stage, sequence) = if self.overlay_removed.is_some() {
            ("post-overlay", &mut self.post)
        } else if self.overlay_start.is_some() {
            ("under overlay", &mut self.during)
        } else {
            ("pre-overlay", &mut self.pre)
        };
        if let Some(marker) = marker
            && sequence.observe(marker)
        {
            println!("[rgb] {stage} {} at {elapsed} ms", LABELS[marker]);
        }

        if self.pre.run >= 3 && self.overlay_start.is_none() {
            self.overlay_start = Some(now);
        }
        if self.overlay_start.is_some() && self.overlay_removed.is_none() {
            let side = (width.min(height) / 8) as i32;
            let square = FRect::new(
                (x[1] - side / 2) as f32,
                (y - side / 2) as f32,
                side as f32,
                side as f32,
            );
            canvas.set_draw_color(Color::MAGENTA);
            let drawn = canvas.fill_rect(square);
            canvas.set_draw_color(Color::BLACK);
            drawn?;
            if pixel(canvas, x[1], y)? != Pixel::Magenta {
                return Err(
                    "RGB verification: local magenta overlay failed SDL renderer readback".into(),
                );
            }
            if self.overlay_start == Some(now) {
                println!(
                    "[rgb] Local magenta overlay verified in SDL before present at {elapsed} ms"
                );
            }
        }
        Ok(self
            .overlay_removed
            .is_some_and(|at| now.duration_since(at) >= CLEAR_TIME)
            && self.post.run >= 3)
    }

    pub fn presented(&mut self) {
        self.completed = true;
        println!(
            "[rgb] PASS: rotating bars after 10 seconds without decoded magenta; press Ctrl+C to verify clean stop"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdl3::surface::Surface;

    fn bars(canvas: &mut Canvas<Surface<'_>>, phase: usize) {
        let colors = [Color::RED, Color::GREEN, Color::BLUE];
        for (index, (left, width)) in [(0., 38.), (38., 14.), (52., 38.)].into_iter().enumerate() {
            canvas.set_draw_color(colors[(index + phase) % 3]);
            canvas.fill_rect(FRect::new(left, 0., width, 90.)).unwrap();
        }
        canvas.set_draw_color(Color::BLACK);
    }

    #[test]
    fn software_renderer_reads_remote_bars_and_checks_the_local_overlay() {
        let surface = Surface::new(90, 90, PixelFormat::RGB24).unwrap();
        let mut canvas = surface.into_canvas().unwrap();
        let mut oracle = Oracle::new();
        for phase in 0..3 {
            bars(&mut canvas, phase);
            assert!(!oracle.draw(&mut canvas).unwrap());
            canvas.present();
        }
        assert_eq!(pixel(&canvas, 45, 46).unwrap(), Pixel::Magenta);

        // The next coded picture replaces the overlay before the oracle samples it.
        bars(&mut canvas, 0);
        assert!(!oracle.draw(&mut canvas).unwrap());
        oracle.overlay_start = Some(Instant::now() - OVERLAY_TIME);
        for phase in 0..3 {
            bars(&mut canvas, phase);
            assert!(!oracle.draw(&mut canvas).unwrap());
        }
        oracle.overlay_removed = Some(Instant::now() - CLEAR_TIME);
        assert!(oracle.draw(&mut canvas).unwrap());
        canvas.present();
        oracle.presented();
        assert!(oracle.complete());
    }

    #[test]
    fn magenta_in_decoded_markers_fails_verification() {
        let surface = Surface::new(90, 90, PixelFormat::RGB24).unwrap();
        let mut canvas = surface.into_canvas().unwrap();
        bars(&mut canvas, 0);
        canvas.set_draw_color(Color::RGB(225, 39, 210));
        canvas.fill_rect(FRect::new(42., 42., 8., 8.)).unwrap();
        let error = Oracle::new().draw(&mut canvas).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("magenta appeared in decoded content")
        );
    }
}
