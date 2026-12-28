//! Section 7 of the design, except `fallback`.
use super::{
    Outcome,
    ffi::*,
    pattern::{self, BLOCK, Buffer, Pool, Yuv},
    reference::Space,
    sdl::*,
};
use sdl3::sys::{self, blendmode::*, pixels::*, render::*, surface::SDL_ScaleMode, video::*};
use std::{
    env,
    path::PathBuf,
    process::{Command, ExitCode},
    ptr,
    time::Instant,
};

/// Even, and wide enough that both planes have row padding.
const W: usize = 642;
const H: usize = 362;
const BT709: i32 = 1;

const SPACES: [(Space, SDL_Colorspace); 4] = [
    (
        Space {
            matrix: 6,
            full: false,
        },
        SDL_COLORSPACE_BT601_LIMITED,
    ),
    (
        Space {
            matrix: 6,
            full: true,
        },
        SDL_COLORSPACE_BT601_FULL,
    ),
    (
        Space {
            matrix: 1,
            full: false,
        },
        SDL_COLORSPACE_BT709_LIMITED,
    ),
    (
        Space {
            matrix: 1,
            full: true,
        },
        SDL_COLORSPACE_BT709_FULL,
    ),
];

fn drained() -> Result<(), String> {
    match unsafe { ml_surface_drain(1000) } {
        0 => Ok(()),
        live => Err(format!(
            "{live} owners still live 1 s after the work finished: {:?}",
            counts()
        )),
    }
}

/// Every owner and texture made since `before` is gone.
fn balanced(before: Counts) -> Result<Counts, String> {
    let now = counts();
    let owners = (
        now.owners_created - before.owners_created,
        now.owners_destroyed - before.owners_destroyed,
    );
    let textures = (
        now.textures_created - before.textures_created,
        now.textures_destroyed - before.textures_destroyed,
    );
    if owners.0 != owners.1 || textures.0 != textures.1 {
        return Err(format!(
            "unbalanced: owners {}/{}, textures {}/{}",
            owners.0, owners.1, textures.0, textures.1
        ));
    }
    if now.peak_live > 4 {
        return Err(format!("peak_live={}", now.peak_live));
    }
    Ok(now)
}

/// One picture drawn directly into a target of its own size.
fn direct(
    screen: &Screen,
    surface: &Surface,
    buffer: &Buffer,
    space: Space,
    size: (usize, usize),
) -> Result<Image, String> {
    surface.must_import(buffer.0, space.matrix, space.full.into())?;
    screen.render(size.0, size.1, || {
        surface.must_draw(rect(0, 0, size.0, size.1))
    })
}

pub fn colour() -> Outcome {
    let screen = Screen::open(W as i32, H as i32)?;
    let surface = Surface::open(&screen, W, H, false)?;
    let before = counts();
    let (mut to_reference, mut to_copy) = (Worst::default(), Worst::default());
    let mut blacks = Vec::new();
    let mut cases = Vec::new();
    for (space, colorspace) in SPACES {
        let (mut case_ref, mut case_copy) = (0, 0);
        for yuv in pattern::colours(W, H) {
            let label = format!("{} {}", space.name(), yuv.name);
            let buffer = Buffer::new(&yuv, space.full, true)?;
            let image = direct(&screen, &surface, &buffer, space, (W, H))
                .map_err(|e| format!("{label}: {e}"))?;
            case_ref = case_ref.max(to_reference.scan(&label, &image, |x, y| {
                // The last block of a row or column is cut short.
                (pattern::interior(x, y) && x < W - W % BLOCK && y < H - H % BLOCK).then(|| {
                    let c = y / 2 * (W / 2) + x / 2;
                    space.rgb(yuv.y[y * W + x], yuv.cb[c], yuv.cr[c])
                })
            }));
            let texture = screen.iyuv(&yuv, colorspace, false)?;
            let copy = screen.render(W, H, || screen.copy(&texture, rect(0, 0, W, H)))?;
            case_copy = case_copy.max(to_copy.scan(&label, &image, |x, y| Some(copy.rgb(x, y))));
        }
        let black = Yuv::solid(W, H, (16, 128, 128));
        let buffer = Buffer::new(&black, space.full, true)?;
        blacks.push(direct(&screen, &surface, &buffer, space, (W, H))?.rgb(W / 2, H / 2)[0]);
        cases.push(format!("{}={case_ref}/{case_copy}", space.name()));
    }
    for pair in blacks.chunks(2) {
        if pair[0].abs_diff(pair[1]) <= 10 {
            return Err(format!(
                "code 16 black is {} limited and {} full: range ignored",
                pair[0], pair[1]
            ));
        }
    }

    // Unspecified matrix is BT.709; unspecified range follows the pixel format.
    let bars = &pattern::colours(W, H)[3];
    for full in [false, true] {
        let space = Space {
            matrix: BT709,
            full,
        };
        let buffer = Buffer::new(bars, full, true)?;
        let want = direct(&screen, &surface, &buffer, space, (W, H))?;
        surface.must_import(buffer.0, 2, -1)?;
        let got = screen.render(W, H, || surface.must_draw(rect(0, 0, W, H)))?;
        if got.bgra != want.bgra {
            return Err(format!(
                "matrix 2, range -1 on a {} buffer differs from {}",
                if full { "420f" } else { "420v" },
                space.name()
            ));
        }
    }

    let mut refused = Vec::new();
    for full in [false, true] {
        let buffer = Buffer::new(bars, full, true)?;
        let status = surface.import(buffer.0, 9, full.into());
        if status >= 0 || status == SETUP || status == BUSY {
            return Err(format!(
                "BT.2020 import returned {status} ({}), want a refusal",
                status_name(status)
            ));
        }
        refused.push(status_name(status));
        surface.reset();
        if buffer.retains() != 1 {
            return Err("refused BT.2020 import kept a retain".into());
        }
    }
    drop(surface);
    drained()?;
    balanced(before)?;
    let detail = format!(
        "direct-vs-f64={} (limit 2) direct-vs-copy={} (limit 1) per-case {} black limited/full={blacks:?} (601, 709) bt2020={refused:?}",
        to_reference.error,
        to_copy.error,
        cases.join(" ")
    );
    if to_reference.error > 2 || to_copy.error > 1 {
        return Err(format!(
            "{detail}; worst: {}; {}",
            to_reference.what, to_copy.what
        ));
    }
    Ok(detail)
}

pub fn scale() -> Outcome {
    const SW: usize = 320;
    const SH: usize = 180;
    let screen = Screen::open(800, 450)?;
    let checker = Yuv::build(
        "checker",
        SW,
        SH,
        |x, y| if (x + y) % 2 == 0 { 40 } else { 200 },
        |_, _| (128, 128),
    );
    let space = Space {
        matrix: BT709,
        full: false,
    };
    let luma = |x: usize, y: usize| f64::from(checker.y[y * SW + x]);
    // Bilinear sample at source position (u, v), clamped at the edges.
    let sample = |u: f64, v: f64| {
        let (u, v) = (u.clamp(0.0, (SW - 1) as f64), v.clamp(0.0, (SH - 1) as f64));
        let (x, y) = (u.floor() as usize, v.floor() as usize);
        let (x1, y1) = ((x + 1).min(SW - 1), (y + 1).min(SH - 1));
        let (a, b) = (u - x as f64, v - y as f64);
        (luma(x, y) * (1.0 - a) + luma(x1, y) * a) * (1.0 - b)
            + (luma(x, y1) * (1.0 - a) + luma(x1, y1) * a) * b
    };
    let mut detail = Vec::new();
    let mut bad = Vec::new();
    let mut pictures = Vec::new();
    for linear in [false, true] {
        let surface = Surface::open(&screen, SW, SH, linear)?;
        let buffer = Buffer::new(&checker, false, true)?;
        let image = direct(&screen, &surface, &buffer, space, (2 * SW, 2 * SH))?;
        let name = if linear { "linear" } else { "nearest" };
        let mut worst = Worst::default();
        worst.scan(name, &image, |x, y| {
            let value = if linear {
                let at = |p: usize| (p as f64 + 0.5) / 2.0 - 0.5;
                sample(at(x), at(y))
            } else {
                luma(x / 2, y / 2)
            };
            Some(space.rgb_f64(value, 128.0, 128.0).map(|v| v.round() as u8))
        });
        detail.push(format!("{name}={} (limit 2)", worst.error));
        if worst.error > 2 {
            bad.push(worst.what);
        }
        pictures.push(image);
    }
    let mut apart = Worst::default();
    apart.scan("linear vs nearest", &pictures[1], |x, y| {
        Some(pictures[0].rgb(x, y))
    });
    detail.push(format!("linear-vs-nearest={}", apart.error));
    drained()?;
    if !bad.is_empty() {
        return Err(format!("{}; {}", detail.join(" "), bad.join("; ")));
    }
    Ok(detail.join(" "))
}

/// The colour that identifies frame `n`.
fn code(n: usize) -> (u8, u8, u8) {
    (
        (16 + n * 89 % 220) as u8,
        (16 + n * 53 % 225) as u8,
        (16 + n * 31 % 225) as u8,
    )
}

pub fn stress() -> Outcome {
    const RECTS: usize = 200;
    /// Frames drawn with the GPU stalled, at most the four permits.
    const BATCH: usize = 4;
    const DW: usize = 640;
    const DH: usize = 360;
    // The validation pass runs a shorter one.
    let frames: usize = env::var("ZEROCOPY_FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let screen = Screen::open(DW as i32, DH as i32)?;
    let surface = Surface::open(&screen, W, H, false)?;
    let layer = unsafe { SDL_GetRenderMetalLayer(screen.renderer) };
    let pool = Pool::new(W, H, 6)?;
    let targets = (0..BATCH)
        .map(|_| screen.target(DW, DH))
        .collect::<Result<Vec<_>, _>>()?;
    let space = Space {
        matrix: BT709,
        full: false,
    };
    drained()?;
    let before = counts();
    let (mut checked, mut wrong, mut pool_waits, mut worst) = (0, Vec::new(), 0, 0);
    let mut yuv = Yuv::solid(W, H, code(0));
    let mut frame = |n: usize| -> Result<(), String> {
        let (y, cb, cr) = code(n);
        yuv.y.fill(y);
        yuv.cb.fill(cb);
        yuv.cr.fill(cr);
        let start = Instant::now();
        let buffer = loop {
            if let Some(buffer) = pool.try_get()? {
                break buffer;
            }
            if start.elapsed().as_secs() >= 2 {
                return Err(format!(
                    "frame {n}: all six pool buffers stayed held for 2 s"
                ));
            }
            pool_waits += 1;
            unsafe { sys::timer::SDL_DelayNS(100_000) };
        };
        buffer.fill(&yuv)?;
        surface
            .must_import(buffer.0, BT709, 0)
            .map_err(|e| format!("frame {n}: {e}"))
    };
    let dst = rect(0, 0, DW, DH);
    let mut n = 0;
    while n < frames {
        if n % 50 == 49 {
            // With the GPU stalled, draw several pictures and then overwrite
            // every buffer the pool will give: only unheld ones may come out.
            let stall = Stall::new(layer);
            for (i, target) in targets.iter().enumerate() {
                frame(n + i)?;
                screen.bind(Some(target))?;
                screen.clear();
                surface.must_draw(dst)?;
            }
            screen.bind(None)?;
            unsafe { ml_surface_drain(5) };
            let mut spare = Vec::new();
            while let Some(buffer) = pool.try_get()? {
                buffer.fill(&Yuv::solid(W, H, (235, 16, 240)))?;
                spare.push(buffer);
            }
            drop(spare);
            drop(stall);
            for (i, target) in targets.iter().enumerate() {
                screen.bind(Some(target))?;
                let got = screen.read()?.rgb(DW / 2, DH / 2);
                let (y, cb, cr) = code(n + i);
                let want = space.rgb(y, cb, cr);
                let error = (0..3).map(|c| got[c].abs_diff(want[c])).max().unwrap();
                worst = worst.max(error);
                checked += 1;
                if error > 2 {
                    wrong.push(format!("frame {}: got {got:?} want {want:?}", n + i));
                }
            }
            screen.bind(None)?;
            n += BATCH;
        } else {
            // Two frames to a present: the first one's buffer may be refilled
            // only if something fails to hold it, and the permits run short.
            for _ in 0..if n % 50 == 48 { 1 } else { 2 } {
                frame(n)?;
                screen.clear();
                surface.must_draw(dst)?;
                screen.load(RECTS);
                n += 1;
            }
            screen.present();
        }
    }
    drop(surface);
    drained()?;
    let end = balanced(before)?;
    let timeouts = end.cap_timeouts - before.cap_timeouts;
    let detail = format!(
        "frames={n} checked={checked} wrong={} max_error={worst} (limit 2) owners={}/{} textures={}/{} peak_live={} cap_timeouts={timeouts} pool_waits={pool_waits}",
        wrong.len(),
        end.owners_created - before.owners_created,
        end.owners_destroyed - before.owners_destroyed,
        end.textures_created - before.textures_created,
        end.textures_destroyed - before.textures_destroyed,
        end.peak_live,
    );
    if !wrong.is_empty() || timeouts != 0 || checked < n / 50 * BATCH {
        return Err(format!(
            "{detail}; {}",
            wrong.iter().take(3).cloned().collect::<Vec<_>>().join("; ")
        ));
    }
    Ok(detail)
}

pub fn lease_order() -> Outcome {
    let screen = Screen::open(320, 180)?;
    let surface = Surface::open(&screen, W, H, false)?;
    let layer = unsafe { SDL_GetRenderMetalLayer(screen.renderer) };
    let dst = rect(0, 0, 320, 180);
    drained()?;
    let before = counts();
    let yuv = Yuv::solid(W, H, (120, 90, 200));
    // A pool of one: it can hand its buffer out again only once nothing holds it.
    let one = Pool::new(W, H, 1)?;
    let load = |pool: &Pool| -> Result<(), String> {
        let buffer = pool.try_get()?.ok_or("pool buffer still held")?;
        buffer.fill(&yuv)?;
        surface.must_import(buffer.0, BT709, 0)
    };
    // SDL may commit a picture's command buffer long before present, so the
    // promise is only that it is held while the GPU has not finished with it.
    let held = |pool: &Pool, when: &str, start: Counts| -> Result<(), String> {
        unsafe { ml_surface_drain(100) };
        let now = counts();
        if now.owners_destroyed != start.owners_destroyed {
            return Err(format!(
                "{when}: the owner was destroyed with the GPU stalled"
            ));
        }
        if pool.try_get()?.is_some() {
            return Err(format!("{when}: the pool handed the picture out again"));
        }
        Ok(())
    };
    let released = |pool: &Pool, when: &str| -> Result<(), String> {
        let start = Instant::now();
        while pool.try_get()?.is_none() {
            if start.elapsed().as_secs() >= 1 {
                return Err(format!("{when}: the picture was never released"));
            }
            unsafe { sys::timer::SDL_Delay(1) };
        }
        Ok(())
    };

    // Drawn, then the slot dropped.
    load(&one)?;
    let stall = Stall::new(layer);
    screen.clear();
    surface.must_draw(dst)?;
    let start = counts();
    surface.reset();
    let dropped = counts().textures_destroyed - start.textures_destroyed;
    if dropped != 1 {
        return Err(format!("reset destroyed {dropped} textures, want 1"));
    }
    screen.present();
    held(&one, "after draw, reset and present", start)?;
    drop(stall);
    released(&one, "after the draw")?;
    drained()?;

    // The same for a redraw in a later command buffer.
    load(&one)?;
    screen.clear();
    surface.must_draw(dst)?;
    screen.present();
    screen.pump(100);
    if unsafe { ml_surface_drain(0) } != 1 {
        return Err("the current picture was not kept after present".into());
    }
    let stall = Stall::new(layer);
    screen.clear();
    surface.must_redraw(dst)?;
    let start = counts();
    surface.reset();
    screen.present();
    held(&one, "after redraw, reset and present", start)?;
    drop(stall);
    released(&one, "after the redraw")?;
    drained()?;

    // Replaced by a newer picture.
    let second = Pool::new(W, H, 1)?;
    load(&one)?;
    let stall = Stall::new(layer);
    screen.clear();
    surface.must_draw(dst)?;
    let start = counts();
    load(&second)?;
    surface.must_draw(dst)?;
    screen.present();
    held(&one, "after the next picture's draw and present", start)?;
    drop(stall);
    released(&one, "after being replaced")?;
    surface.reset();
    drained()?;
    drop(surface);
    balanced(before)?;
    Ok("draw/redraw/replace: owner alive while the GPU is stalled, released after".into())
}

pub fn faults() -> Outcome {
    let screen = Screen::open(800, 450)?;
    let surface = Surface::open(&screen, W, H, false)?;
    let yuv = &pattern::colours(W, H)[3];
    let small = Yuv::solid(W - 2, H, (100, 128, 128));
    drained()?;
    let first = counts();
    let mut bad = Vec::new();
    let mut seen = Vec::new();

    let mut cases: Vec<(&str, Buffer, i32)> = vec![
        ("wrong-size", Buffer::new(&small, false, true)?, 0),
        ("no-iosurface", Buffer::new(yuv, false, false)?, 0),
        ("420v-as-full", Buffer::new(yuv, false, true)?, 1),
        ("420f-as-limited", Buffer::new(yuv, true, true)?, 0),
    ];
    for (name, code) in [
        ("bgra", b"BGRA"),
        ("10bit-x420", b"x420"),
        ("444v", b"444v"),
    ] {
        cases.push((name, Buffer::empty(W, H, fourcc(code), true)?, 0));
    }
    cases.push((
        "odd-size",
        Buffer::empty(W - 1, H - 1, fourcc(b"420v"), true)?,
        0,
    ));

    for (name, buffer, full) in &cases {
        let before = counts();
        let retains = buffer.retains();
        let status = surface.import(buffer.0, BT709, *full);
        let after = counts();
        seen.push(format!("{name}={}", status_name(status)));
        if !matches!(status, FORMAT | IMPORT | METADATA) {
            bad.push(format!("{name}: status {status} ({})", status_name(status)));
        }
        if status == OK {
            surface.reset();
        }
        if after.owners_created - before.owners_created
            != after.owners_destroyed - before.owners_destroyed
            || after.textures_created - before.textures_created
                != after.textures_destroyed - before.textures_destroyed
        {
            bad.push(format!("{name}: left an owner or a texture"));
        }
        if buffer.retains() != retains {
            bad.push(format!(
                "{name}: retain count {retains} -> {}",
                buffer.retains()
            ));
        }
    }

    // Nothing was accepted, so there is nothing to draw.
    let dst = rect(0, 0, W, H);
    screen.clear();
    for (name, status) in [("draw", surface.draw(dst)), ("redraw", surface.redraw(dst))] {
        if status != STATE {
            bad.push(format!("{name} without a picture: {}", status_name(status)));
        }
    }
    screen.present();

    // A second import before the draw replaces the first or is refused.
    let a = Buffer::new(yuv, false, true)?;
    let b = Buffer::new(yuv, false, true)?;
    surface.must_import(a.0, BT709, 0)?;
    let status = surface.import(b.0, BT709, 0);
    seen.push(format!("import-over-pending={}", status_name(status)));
    if !matches!(status, OK | STATE) {
        bad.push(format!(
            "import over a pending picture: {}",
            status_name(status)
        ));
    }
    surface.reset();
    drained()?;
    if a.retains() != 1 || b.retains() != 1 {
        bad.push(format!(
            "reset left retains {} and {}",
            a.retains(),
            b.retains()
        ));
    }

    // Four live pictures, then a fifth.
    let holders = (0..4)
        .map(|_| Surface::open(&screen, W, H, false))
        .collect::<Result<Vec<_>, _>>()?;
    let buffers = (0..5)
        .map(|_| Buffer::new(yuv, false, true))
        .collect::<Result<Vec<_>, _>>()?;
    for (holder, buffer) in holders.iter().zip(&buffers) {
        holder
            .must_import(buffer.0, BT709, 0)
            .map_err(|e| format!("filling permits: {e}"))?;
    }
    let before = counts();
    let start = Instant::now();
    let status = surface.import(buffers[4].0, BT709, 0);
    let waited = start.elapsed().as_millis();
    let after = counts();
    seen.push(format!("fifth={} after {waited}ms", status_name(status)));
    if status != BUSY {
        bad.push(format!("fifth picture: {}, want BUSY", status_name(status)));
    }
    if !(40..1000).contains(&waited) {
        bad.push(format!("fifth import waited {waited} ms, want about 50"));
    }
    if after.cap_timeouts != before.cap_timeouts + 1 {
        bad.push("cap_timeouts did not rise by one".into());
    }
    if after.owners_created != before.owners_created || buffers[4].retains() != 1 {
        bad.push("BUSY import left an owner or a retain".into());
    }
    holders[0].reset();
    let status = surface.import(buffers[4].0, BT709, 0);
    if status != OK {
        bad.push(format!("import after a release: {}", status_name(status)));
    }
    surface.reset();
    drop(holders); // close must release the other three pending pictures
    drop(surface);
    unsafe { ml_surface_close(ptr::null_mut()) };
    drained()?;
    balanced(first)?;
    if bad.is_empty() {
        Ok(seen.join(" "))
    } else {
        Err(format!("{}; {}", bad.join("; "), seen.join(" ")))
    }
}

pub fn hud() -> Outcome {
    let screen = Screen::open(800, 450)?;
    let surface = Surface::open(&screen, W, H, false)?;
    let yuv = &pattern::colours(W, H)[3];
    let buffer = Buffer::new(yuv, false, true)?;
    let space = Space {
        matrix: BT709,
        full: false,
    };
    drained()?;
    let before = counts();
    let (tw, th) = (W + 128, H + 64);
    let (ox, oy) = (64, 32);
    let dst = rect(ox, oy, W, H);
    let r = screen.renderer;
    // A glyph-like 16x16 texture: opaque yellow checks on transparent.
    let glyph = unsafe {
        let t = Texture(SDL_CreateTexture(
            r,
            SDL_PIXELFORMAT_ARGB8888,
            SDL_TEXTUREACCESS_STATIC,
            16,
            16,
        ));
        if t.0.is_null() {
            return Err(sdl_error());
        }
        SDL_SetTextureBlendMode(t.0, SDL_BLENDMODE_BLEND);
        SDL_SetTextureScaleMode(t.0, SDL_ScaleMode::NEAREST);
        t
    };
    let pixels: Vec<u32> = (0..256)
        .map(|i| {
            if (i % 16 / 4 + i / 64) % 2 == 0 {
                0xffff_ff00
            } else {
                0
            }
        })
        .collect();
    // Opaque boxes: two in the borders, one over the picture.
    const BOXES: [(i32, i32, [u8; 4]); 3] = [
        (4, 4, [255, 0, 0, 255]),
        (740, 400, [0, 255, 0, 255]),
        (100, 60, [0, 0, 255, 255]),
    ];
    const ALPHA: u8 = 128;
    let overlay = || -> Result<(), String> {
        // The upload ends SDL's render pass early, between the video and the HUD.
        if !unsafe { SDL_UpdateTexture(glyph.0, ptr::null(), pixels.as_ptr().cast(), 64) } {
            return Err(sdl_error());
        }
        for (x, y, c) in BOXES {
            screen.fill(rect(x, y, 20, 20), c);
        }
        screen.fill(rect(200, 100, 120, 60), [255, 255, 255, ALPHA]);
        screen.copy(&glyph, rect(400, 200, 16, 16))
    };
    let within = |x: usize, y: usize, bx: usize, by: usize, w: usize, h: usize| {
        x >= bx && y >= by && x < bx + w && y < by + h
    };

    surface.must_import(buffer.0, BT709, 0)?;
    let plain = screen.render(tw, th, || surface.must_draw(dst))?;
    let mut picture = Worst::default();
    picture.scan("video alone", &plain, |x, y| {
        let (vx, vy) = (x.checked_sub(ox as usize)?, y.checked_sub(oy as usize)?);
        if vx >= W - W % BLOCK || vy >= H - H % BLOCK || !pattern::interior(vx, vy) {
            return None;
        }
        let c = vy / 2 * (W / 2) + vx / 2;
        Some(space.rgb(yuv.y[vy * W + vx], yuv.cb[c], yuv.cr[c]))
    });

    let mut video = Worst::default();
    let mut overlaid = Worst::default();
    for again in [false, true] {
        let with_hud = screen.render(tw, th, || {
            if again {
                surface.must_redraw(dst)?;
            } else {
                surface.must_import(buffer.0, BT709, 0)?;
                surface.must_draw(dst)?;
            }
            overlay()
        })?;
        let hud_pixel = |x: usize, y: usize| -> Option<[u8; 3]> {
            for (bx, by, c) in BOXES {
                if within(x, y, bx as usize, by as usize, 20, 20) {
                    return Some([c[0], c[1], c[2]]);
                }
            }
            (within(x, y, 400, 200, 16, 16) && ((x - 400) / 4 + (y - 200) / 4) % 2 == 0)
                .then_some([255, 255, 0])
        };
        overlaid.scan("opaque HUD", &with_hud, hud_pixel);
        video.scan("video around the HUD", &with_hud, |x, y| {
            (hud_pixel(x, y).is_none() && !within(x, y, 200, 100, 120, 60)).then(|| plain.rgb(x, y))
        });
        let mut blend = Worst::default();
        blend.scan("blended HUD", &with_hud, |x, y| {
            within(x, y, 200, 100, 120, 60).then(|| {
                let a = f64::from(ALPHA) / 255.0;
                plain
                    .rgb(x, y)
                    .map(|v| (255.0 * a + f64::from(v) * (1.0 - a)).round() as u8)
            })
        });
        if blend.error > 1 {
            return Err(blend.what);
        }
    }
    drop(surface);
    drained()?;
    balanced(before)?;
    let detail = format!(
        "video-vs-f64={} (limit 2) video-outside-hud={} (limit 0) opaque-hud={} (limit 0)",
        picture.error, video.error, overlaid.error
    );
    if picture.error > 2 || video.error != 0 || overlaid.error != 0 {
        return Err(format!(
            "{detail}; {} {} {}",
            picture.what, video.what, overlaid.what
        ));
    }
    Ok(detail)
}

/// Import a solid picture for step `n`.
fn solid(surface: &Surface, n: usize) -> Result<(), String> {
    let buffer = Buffer::new(&Yuv::solid(W, H, code(n)), false, true)?;
    surface.must_import(buffer.0, BT709, 0)
}

/// The window shows the picture of step `n`. Read before present.
fn shows(screen: &Screen, n: usize) -> Result<u8, String> {
    let image = screen.read()?;
    let got = image.rgb(image.w / 2, image.h / 2);
    let (y, cb, cr) = code(n);
    let want = Space {
        matrix: BT709,
        full: false,
    }
    .rgb(y, cb, cr);
    let error = (0..3).map(|c| got[c].abs_diff(want[c])).max().unwrap();
    if error > 2 {
        return Err(format!(
            "{}x{} window shows {got:?}, want {want:?}",
            image.w, image.h
        ));
    }
    Ok(error)
}

fn whole(screen: &Screen) -> sys::rect::SDL_FRect {
    let (w, h) = screen.output_size();
    rect(0, 0, w, h)
}

pub fn resize() -> Outcome {
    const RESIZES: usize = 200;
    let screen = Screen::open(640, 360)?;
    let surface = Surface::open(&screen, W, H, true)?;
    drained()?;
    let before = counts();
    let mut sizes = std::collections::BTreeSet::new();
    let (mut current, mut checks, mut worst) = (0, 0, 0);
    for i in 0..RESIZES {
        let (w, h) = (320 + (i * 37 % 480) as i32, 200 + (i * 53 % 300) as i32);
        let checking = i % 20 == 19;
        unsafe {
            SDL_SetWindowSize(screen.window, w, h);
            if checking {
                SDL_SyncWindow(screen.window);
            }
        }
        screen.pump(2);
        sizes.insert(screen.output_size());
        screen.clear();
        // Alternate a new picture with a redraw of the current one.
        let status = if i % 2 == 0 {
            solid(&surface, i)?;
            current = i;
            surface.draw(whole(&screen))
        } else {
            surface.redraw(whole(&screen))
        };
        if status != OK {
            return Err(format!(
                "resize {i} ({w}x{h}): {} {}",
                status_name(status),
                surface.error()
            ));
        }
        if checking {
            worst = worst.max(shows(&screen, current).map_err(|e| format!("resize {i}: {e}"))?);
            checks += 1;
        }
        screen.present();
    }
    drop(surface);
    drained()?;
    let end = balanced(before)?;
    let no_pass = end.no_pass - before.no_pass;
    if sizes.len() < 20 {
        return Err(format!(
            "only {} output sizes: resizes did not take",
            sizes.len()
        ));
    }
    if no_pass != 0 {
        return Err(format!("no_pass={no_pass} while visible"));
    }
    Ok(format!(
        "resizes={RESIZES} distinct_sizes={} checks={checks} max_error={worst} no_pass=0 live=0",
        sizes.len()
    ))
}

pub fn occluded() -> Outcome {
    let screen = Screen::open(640, 360)?;
    let surface = Surface::open(&screen, W, H, false)?;
    screen.pump(300);
    drained()?;
    let before = counts();
    let mut n = 0;
    let mut current = 0;
    let mut cycles = |count: usize, current: &mut usize| -> Result<(u64, u64), String> {
        let (mut ok, mut no_pass) = (0, 0);
        for i in 0..count {
            screen.clear();
            let status = if i % 2 == 0 {
                n += 1;
                solid(&surface, n)?;
                *current = n;
                surface.draw(whole(&screen))
            } else {
                surface.redraw(whole(&screen))
            };
            match status {
                OK => ok += 1,
                NO_PASS => no_pass += 1,
                s => return Err(format!("{}: {}", status_name(s), surface.error())),
            }
            screen.present();
        }
        Ok((ok, no_pass))
    };
    cycles(10, &mut current)?;
    unsafe {
        SDL_MinimizeWindow(screen.window);
        SDL_SyncWindow(screen.window);
    }
    screen.pump(1000);
    let minimised = unsafe { SDL_GetWindowFlags(screen.window) } & SDL_WINDOW_MINIMIZED != 0;
    let (hidden_ok, hidden_no_pass) = cycles(30, &mut current)?;
    unsafe {
        SDL_RestoreWindow(screen.window);
        SDL_RaiseWindow(screen.window);
        SDL_SyncWindow(screen.window);
    }
    screen.pump(1000);
    let restored = cycles(20, &mut current)?;
    screen.pump(100);

    // No drawable at all: nothing is encoded and the picture stays current.
    let starved = NoDrawable::new(unsafe { SDL_GetRenderMetalLayer(screen.renderer) });
    let mut statuses = Vec::new();
    screen.clear();
    solid(&surface, 1000)?;
    statuses.push(surface.draw(whole(&screen)));
    screen.present();
    screen.clear();
    statuses.push(surface.redraw(whole(&screen)));
    screen.present();
    drop(starved);
    screen.pump(100);
    screen.clear();
    surface.must_redraw(whole(&screen))?;
    let error = shows(&screen, 1000).map_err(|e| format!("after the layer came back: {e}"))?;
    screen.present();
    drop(surface);
    drained()?;
    let end = balanced(before)?;
    let counted = end.no_pass - before.no_pass;
    let starved_statuses: Vec<_> = statuses.iter().map(|&s| status_name(s)).collect();
    let starved_no_pass = statuses.iter().filter(|&&s| s == NO_PASS).count() as u64;
    let detail = format!(
        "minimised={minimised} while_minimised ok={hidden_ok} no_pass={hidden_no_pass} after_restore ok={} no_pass={} no_drawable={starved_statuses:?} counted_no_pass={counted} max_error={error} live=0",
        restored.0, restored.1
    );
    if !minimised
        || starved_no_pass != 2
        || counted != hidden_no_pass + restored.1 + starved_no_pass
    {
        return Err(detail);
    }
    Ok(detail)
}

pub fn flush() -> Outcome {
    const RESETS: usize = 500;
    let screen = Screen::open(320, 180)?;
    let surface = Surface::open(&screen, W, H, false)?;
    drained()?;
    let before = counts();
    let dst = rect(0, 0, 320, 180);
    for i in 0..RESETS {
        solid(&surface, i)?;
        screen.clear();
        // Reset a pending picture, a drawn one, or a presented one.
        if i % 3 != 0 {
            surface
                .must_draw(dst)
                .map_err(|e| format!("cycle {i}: {e}"))?;
        }
        if i % 3 == 2 {
            screen.present();
            screen.clear();
        }
        surface.reset();
        let status = surface.redraw(dst);
        if status != STATE {
            return Err(format!(
                "cycle {i}: redraw after reset returned {}",
                status_name(status)
            ));
        }
        screen.present();
    }
    drop(surface);
    drained()?;
    let end = balanced(before)?;
    let owners = end.owners_created - before.owners_created;
    let no_pass = end.no_pass - before.no_pass;
    let timeouts = end.cap_timeouts - before.cap_timeouts;
    let detail = format!(
        "resets={RESETS} owners={owners}/{} no_pass={no_pass} cap_timeouts={timeouts} peak_live={} live=0",
        end.owners_destroyed - before.owners_destroyed,
        end.peak_live
    );
    if owners != RESETS as u64 || no_pass != 0 || timeouts != 0 {
        return Err(detail);
    }
    Ok(detail)
}

/// Draws that never reach a present must not keep their permits, session after
/// session. Runs as a child: a leak would starve every later test.
pub fn dropped() -> Outcome {
    in_child("dropped")
}

pub fn dropped_child() -> Outcome {
    const SESSIONS: usize = 6;
    let yuv = &pattern::colours(W, H)[3];
    let mut live = Vec::new();
    for session in 0..SESSIONS {
        pooled(|| -> Result<(), String> {
            let screen = Screen::open(320, 180)?;
            let surface = Surface::open(&screen, W, H, false)?;
            let dst = rect(0, 0, 320, 180);
            screen.clear();
            // Several pictures and redraws, and no present.
            for _ in 0..1 + session % 3 {
                let buffer = Buffer::new(yuv, false, true)?;
                surface
                    .must_import(buffer.0, BT709, 0)
                    .and_then(|()| surface.must_draw(dst))
                    .map_err(|e| format!("session {session}: {e}; live after each: {live:?}"))?;
                surface.must_redraw(dst)?;
            }
            // Torn down with and without a reset first.
            if session % 2 == 0 {
                surface.reset();
            }
            Ok(())
        })?;
        live.push(unsafe { ml_surface_drain(500) });
    }
    if live.iter().any(|&n| n != 0) {
        return Err(format!(
            "owners still live after each teardown: {live:?}, want all 0"
        ));
    }
    Ok(format!(
        "{SESSIONS} sessions torn down without a present, live=0 after each"
    ))
}

/// A `nextDrawable` that fails once or twice must not be reported as a picture
/// on screen. Runs as a child, like `dropped`.
pub fn intermittent() -> Outcome {
    in_child("intermittent")
}

pub fn intermittent_child() -> Outcome {
    let screen = Screen::open(640, 360)?;
    let surface = Surface::open(&screen, W, H, false)?;
    let layer = unsafe { SDL_GetRenderMetalLayer(screen.renderer) };
    drained()?;
    let mut seen = Vec::new();
    let mut bad = Vec::new();
    let mut n = 0;
    // Without a clear queued first, a single nil is already SDL's own.
    for (nils, clear) in [(1, true), (2, true), (1, false)] {
        for redraw in [false, true] {
            let name = format!(
                "{}{} nil x{nils}",
                if redraw { "redraw" } else { "draw" },
                if clear { "" } else { " without clear" }
            );
            // An ordinary frame first, so that no drawable is in hand.
            n += 1;
            screen.clear();
            solid(&surface, n)?;
            surface.must_draw(whole(&screen))?;
            screen.present();
            screen.pump(50);

            if clear {
                screen.clear();
            }
            if !redraw {
                n += 1;
                solid(&surface, n)?;
            }
            let failing = NilDrawables::new(layer, nils);
            let status = if redraw {
                surface.redraw(whole(&screen))
            } else {
                surface.draw(whole(&screen))
            };
            let taken = failing.taken(nils);
            drop(failing);
            if taken == 0 {
                return Err(format!("{name}: SDL never asked for a drawable"));
            }
            match status {
                OK => {
                    if let Err(e) = shows(&screen, n) {
                        bad.push(format!("{name}: reported OK but {e}"));
                    }
                }
                NO_PASS => {}
                s => bad.push(format!("{name}: {}", status_name(s))),
            }
            seen.push(format!("{name}={}", status_name(status)));
            // The player neither clears nor presents after a miss.
            if status == OK {
                screen.present();
            }

            // The next frame has the picture.
            let status = surface.redraw(whole(&screen));
            if status != OK {
                bad.push(format!("{name}: next frame {}", status_name(status)));
            } else if let Err(e) = shows(&screen, n) {
                bad.push(format!("{name}: next frame {e}"));
            }
            screen.present();
        }
    }
    surface.reset();
    drop(surface);
    drained()?;
    if bad.is_empty() {
        Ok(seen.join(", "))
    } else {
        Err(bad.join("; "))
    }
}

/// Run `name`'s child body in its own process.
fn in_child(name: &str) -> Outcome {
    let out = Command::new(env::current_exe().map_err(|e| e.to_string())?)
        .arg(format!("child-{name}"))
        .output()
        .map_err(|e| format!("run the child: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = |tag: &str| text.lines().find_map(|l| l.strip_prefix(tag));
    match (line("child-pass "), line("child-fail ")) {
        (Some(detail), _) if out.status.success() => Ok(detail.into()),
        (_, Some(why)) => Err(why.into()),
        _ => Err(format!(
            "child ended with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )),
    }
}

pub fn child(result: Outcome) -> ExitCode {
    match result {
        Ok(detail) => {
            println!("child-pass {detail}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            println!("child-fail {}", why.replace('\n', " | "));
            ExitCode::FAILURE
        }
    }
}

/// Run under `leaks`: 600 frames, direct or (baseline) the copy path.
pub fn leaks_child(zero_copy: bool) -> ExitCode {
    let run = || -> Result<(), String> {
        let screen = Screen::open(640, 360)?;
        let yuv = &pattern::colours(W, H)[3];
        let dst = rect(0, 0, 640, 360);
        if zero_copy {
            let surface = Surface::open(&screen, W, H, false)?;
            let pool = Pool::new(W, H, 6)?;
            for i in 0..600 {
                let buffer = pool.try_get()?.ok_or("pool exhausted")?;
                buffer.fill(yuv)?;
                surface.must_import(buffer.0, BT709, 0)?;
                screen.clear();
                surface.must_draw(dst)?;
                screen.present();
                if i % 100 == 99 {
                    surface.reset();
                }
            }
            drop(surface);
            drained()?;
            println!("leaks-run {:?}", counts());
        } else {
            let texture = screen.iyuv(yuv, SDL_COLORSPACE_BT709_LIMITED, false)?;
            for _ in 0..600 {
                screen.clear();
                screen.copy(&texture, dst)?;
                screen.present();
            }
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("FAIL leaks child: {e}");
            ExitCode::FAILURE
        }
    }
}

/// SIP drops DYLD_* when /usr/bin/leaks starts, so libraries installed as
/// @loader_path/../Frameworks need that layout around the executable.
fn staged() -> Result<(Option<tempfile::TempDir>, PathBuf), String> {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let Some(libraries) = env::var_os("DYLD_LIBRARY_PATH") else {
        return Ok((None, exe));
    };
    let io = |e: std::io::Error| format!("stage for leaks: {e}");
    let dir = tempfile::tempdir().map_err(io)?;
    let copy = dir.path().join("MacOS/sdl_zerocopy");
    std::fs::create_dir(dir.path().join("MacOS")).map_err(io)?;
    std::fs::copy(&exe, &copy).map_err(io)?;
    let frameworks = dir.path().join("Frameworks");
    std::fs::create_dir(&frameworks).map_err(io)?;
    // Cargo adds its own directories to the variable; only dylibs matter.
    for source in env::split_paths(&libraries) {
        for entry in std::fs::read_dir(source).into_iter().flatten() {
            let path = entry.map_err(io)?.path();
            let to = frameworks.join(path.file_name().unwrap());
            if path.extension().is_some_and(|e| e == "dylib") && !to.exists() {
                std::fs::copy(&path, to).map_err(io)?;
            }
        }
    }
    Ok((Some(dir), copy))
}

/// (leaks, bytes) and the report lines that name this path.
fn run_leaks(mode: &str) -> Result<(u64, u64, Vec<String>), String> {
    let (_dir, exe) = staged()?;
    let out = Command::new("/usr/bin/leaks")
        .args(["--atExit", "--"])
        .arg(exe)
        .arg(mode)
        .env("MallocStackLogging", "1")
        .output()
        .map_err(|e| format!("run leaks: {e}"))?;
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if let Some(line) = text.lines().find(|l| l.contains("FAIL leaks child")) {
        return Err(line.into());
    }
    // "Process 123: 2 leaks for 96 total leaked bytes."
    let summary = text
        .lines()
        .find(|l| l.starts_with("Process ") && l.contains("total leaked bytes"))
        .ok_or_else(|| {
            format!(
                "leaks gave no summary for {mode}: {}",
                text.lines().rev().take(5).collect::<Vec<_>>().join(" / ")
            )
        })?;
    let words: Vec<&str> = summary.split_whitespace().collect();
    let number = |i: usize| {
        words
            .get(i)
            .and_then(|w| w.parse().ok())
            .ok_or_else(|| format!("cannot parse: {summary}"))
    };
    let ours = text
        .lines()
        .filter(|l| {
            ["ml_surface", "MlSurface", "MlOwner", "CVPixelBuffer"]
                .iter()
                .any(|n| l.contains(n))
        })
        .map(|l| l.trim().to_string())
        .take(5)
        .collect();
    Ok((number(2)?, number(5)?, ours))
}

pub fn leaks() -> Outcome {
    let direct = run_leaks("leaks-run")?;
    if direct.0 == 0 {
        return Ok("leaks=0 (0 bytes) over 600 frames".into());
    }
    let base = run_leaks("leaks-base")?;
    Err(format!(
        "leaks={} ({} bytes), limit 0; copy-path process {} ({} bytes); ours: {}",
        direct.0,
        direct.1,
        base.0,
        base.1,
        direct.2.join(" / ")
    ))
}

const VALIDATED: [&str; 10] = [
    "colour",
    "stress",
    "lease-order",
    "faults",
    "hud",
    "resize",
    "occluded",
    "flush",
    "dropped",
    "intermittent",
];

pub fn validation() -> Outcome {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let out = Command::new(exe)
        .args(VALIDATED)
        .env("MTL_DEBUG_LAYER", "1")
        .env("ZEROCOPY_FRAMES", "1000")
        .output()
        .map_err(|e| format!("run under validation: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.contains("Metal API Validation Enabled") {
        return Err("no validation banner, so the layer was not active".into());
    }
    let noise: Vec<&str> = stderr
        .lines()
        .filter(|l| {
            !l.trim().is_empty()
                && !l.contains("Validation Enabled")
                && !l.starts_with("[zerocopy]")
        })
        .collect();
    if !noise.is_empty() {
        return Err(format!(
            "{} lines of validation output: {}",
            noise.len(),
            noise
                .iter()
                .take(5)
                .copied()
                .collect::<Vec<_>>()
                .join(" / ")
        ));
    }
    let failed: Vec<&str> = stdout.lines().filter(|l| l.contains(" fail ")).collect();
    if !out.status.success() {
        return Err(format!(
            "child exited {}: {}",
            out.status,
            failed.join(" / ")
        ));
    }
    Ok(format!(
        "no validation output ({}, stress 1000 frames)",
        VALIDATED.join(" ")
    ))
}
