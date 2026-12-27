//! Section 8 tests 1-7.
use super::{Failure, Measured, ffi::*, pattern::{self, Buffer, Yuv}, reference, sdl::*};
use sdl2::sys;
use std::{env, process::{Command, ExitCode}, ptr, time::Instant};

/// Even, and wide enough that both planes have row padding.
const W: usize = 642;
const H: usize = 362;

type Outcome = Result<Measured, Failure>;

fn full_dst(w: usize, h: usize) -> Rect {
    Rect { x: 0, y: 0, w: w as u32, h: h as u32 }
}

fn inside(r: Rect, x: usize, y: usize) -> Option<(usize, usize)> {
    let (dx, dy) = (x as i64 - i64::from(r.x), y as i64 - i64::from(r.y));
    (dx >= 0 && dy >= 0 && dx < i64::from(r.w) && dy < i64::from(r.h))
        .then_some((dx as usize, dy as usize))
}

/// The reference picture for `yuv` scaled nearest into `dst`, black outside.
/// Sample positions are pixel centres.
fn expected(yuv: &Yuv, full: bool, dst: Rect) -> impl Fn(usize, usize) -> [u8; 3] + '_ {
    move |x, y| {
        let Some((x, y)) = inside(dst, x, y) else { return [0, 0, 0] };
        let (dw, dh) = (dst.w as usize, dst.h as usize);
        let index = |p: usize, size: usize, out: usize| (2 * p + 1) * size / (2 * out);
        let (cw, ch) = (yuv.w / 2, yuv.h / 2);
        let luma = yuv.y[index(y, yuv.h, dh) * yuv.w + index(x, yuv.w, dw)];
        let c = index(y, ch, dh) * cw + index(x, cw, dw);
        reference::rgb(luma, yuv.cb[c], yuv.cr[c], full)
    }
}

fn draw_direct(screen: &Screen, metal: &Metal, buffer: &Buffer, full: bool,
               size: (usize, usize), dst: Option<Rect>) -> Result<Image, String> {
    metal.must_import(buffer.0, full)?;
    screen.render(size.0, size.1, || metal.must_draw(screen, dst))
}

fn drained() -> Result<(), String> {
    match unsafe { ml_metal_drain(1000) } {
        0 => Ok(()),
        live => Err(format!("{live} owners still live 1 s after the work finished: {:?}", counts())),
    }
}

/// Every pattern in both ranges at 1:1 nearest against the float64 reference.
fn check_reference(screen: &Screen, metal: &Metal) -> Result<Worst, String> {
    let mut worst = Worst::default();
    let dst = full_dst(W, H);
    for yuv in pattern::all(W, H) {
        for full in [false, true] {
            let format = if full { "420f" } else { "420v" };
            let label = format!("{} {format}", yuv.name);
            let buffer = Buffer::new(&yuv, full, true)?;
            let image = draw_direct(screen, metal, &buffer, full, (W, H), Some(dst))
                .map_err(|e| format!("{label}: {e}"))?;
            if image.bgra.chunks_exact(4).any(|p| p[3] != 255) {
                return Err(format!("{label}: output alpha is not 255"));
            }
            let seen = metal.pixel_format();
            if seen != fourcc(if full { b"420f" } else { b"420v" }) {
                return Err(format!("{label}: ml_metal_pixel_format is {seen:#010x}"));
            }
            let error = worst.scan(&label, &image, expected(&yuv, full, dst));
            println!("  reference {label:<18} max_error={error}");
        }
    }
    Ok(worst)
}

fn verdict(worst: &Worst, limit: u8, note: &str) -> Outcome {
    if worst.error > limit {
        return Err(Failure { error: Some(worst.error), why: worst.what.clone() });
    }
    let note = if worst.what.is_empty() { note.into() } else { format!("{note}; worst: {}", worst.what) };
    Ok(Measured { error: Some(worst.error), note })
}

// 1
pub fn reference() -> Outcome {
    let screen = Screen::open(800, 450)?;
    let metal = Metal::open(&screen, W, H, false)?;
    let mut worst = check_reference(&screen, &metal)?;
    // A null destination means the whole output: the window, which is how the
    // player draws, and a bound target of another size.
    let yuv = &pattern::all(W, H)[0];
    let buffer = Buffer::new(yuv, false, true)?;
    metal.must_import(buffer.0, false)?;
    let image = screen.render_window(|| metal.must_draw(&screen, None))?;
    let dst = full_dst(image.w, image.h);
    // A sample exactly on a texel boundary may take either neighbour under
    // nearest filtering (an odd window height puts the middle row there).
    let tie = |p: usize, size: usize, out: usize| ((2 * p + 1) * size) % (2 * out) == 0;
    let ties = |x: usize, y: usize| tie(x, W, image.w) || tie(x, W / 2, image.w)
        || tie(y, H, image.h) || tie(y, H / 2, image.h);
    let want = expected(yuv, false, dst);
    let error = worst.scan(&format!("bars 420v dst=NULL on the {}x{} window", image.w, image.h),
                           &image, |x, y| if ties(x, y) { image.rgb(x, y) } else { want(x, y) });
    let skipped = (0..image.h).map(|y| (0..image.w).filter(|&x| ties(x, y)).count()).sum::<usize>();
    println!("  reference dst=NULL window      max_error={error} ({}x{}, {skipped} boundary ties skipped)",
             image.w, image.h);
    let image = draw_direct(&screen, &metal, &buffer, false, (W, H), None)?;
    let error = worst.scan("bars 420v dst=NULL into a 642x362 target", &image,
                           expected(yuv, false, full_dst(W, H)));
    println!("  reference dst=NULL target      max_error={error}");
    drained()?;
    verdict(&worst, 1, "1:1 nearest, 420v+420f, 5 patterns")
}

// 2
pub fn parity() -> Outcome {
    let screen = Screen::open(800, 450)?;
    // (source, output, destination): 1:1, and 4K into the 1440p rectangle of a
    // 3440x1440 output, which leaves 440 black columns on each side.
    let cases = [
        (pattern::mosaic(W, H), (W, H), full_dst(W, H)),
        (pattern::mosaic(3840, 2160), (3440, 1440), Rect { x: 440, y: 0, w: 2560, h: 1440 }),
    ];
    let mut parity = Worst::default();
    let mut borders = 0;
    for (yuv, size, dst) in &cases {
        for linear in [false, true] {
            let metal = Metal::open(&screen, yuv.w, yuv.h, linear)?;
            let label = format!("{}x{}->{}x{} {}", yuv.w, yuv.h, dst.w, dst.h,
                                if linear { "linear" } else { "nearest" });
            let texture = screen.iyuv(yuv, linear)?;
            let sdl = screen.render(size.0, size.1, || screen.copy(&texture, *dst))?;
            let buffer = Buffer::new(yuv, false, true)?;
            let direct = draw_direct(&screen, &metal, &buffer, false, *size, Some(*dst))
                .map_err(|e| format!("{label}: {e}"))?;
            let error = parity.scan(&label, &direct, |x, y| sdl.rgb(x, y));
            for y in 0..size.1 {
                for x in (0..size.0).filter(|&x| inside(*dst, x, y).is_none()) {
                    borders += 1;
                    for (who, image) in [("direct", &direct), ("SDL", &sdl)] {
                        if image.rgb(x, y) != [0, 0, 0] {
                            return Err(Failure { error: Some(error), why: format!(
                                "{label}: {who} border pixel ({x},{y}) is {:?}, not black",
                                image.rgb(x, y)) });
                        }
                    }
                }
            }
            let mut info = String::new();
            if !linear {
                // Not gated: how far each path is from the reference.
                let mut d = Worst::default();
                let mut f = Worst::default();
                d.scan("direct", &direct, expected(yuv, false, *dst));
                f.scan("SDL", &sdl, expected(yuv, false, *dst));
                info = format!(" (vs reference: direct={} SDL={})", d.error, f.error);
            }
            println!("  parity 420v {label:<28} direct_vs_SDL={error}{info}");
        }
    }
    // SDL2 has no BT.709 full-range mode, so the player's SDL path cannot show
    // 420f correctly. Report the gap, do not gate on it.
    let yuv = &cases[0].0;
    let dst = cases[0].2;
    let texture = screen.iyuv(yuv, false)?;
    let sdl = screen.render(W, H, || screen.copy(&texture, dst))?;
    let metal = Metal::open(&screen, W, H, false)?;
    let buffer = Buffer::new(yuv, true, true)?;
    let direct = draw_direct(&screen, &metal, &buffer, true, (W, H), Some(dst))?;
    let mut gap = Worst::default();
    gap.scan("420f SDL-as-player", &sdl, |x, y| direct.rgb(x, y));
    println!("  parity 420f info only: direct_vs_SDL(BT709 limited mode)={}", gap.error);
    drained()?;
    verdict(&parity, 2, &format!("420v, 1:1 and 4K->1440p, {borders} border pixels exactly black; 420f gap to F={}", gap.error))
}

// 3
pub fn faults() -> Outcome {
    let screen = Screen::open(800, 450)?;
    let metal = Metal::open(&screen, W, H, false)?;
    let yuv = &pattern::all(W, H)[0];
    let mut bad = Vec::new();
    let mut seen = Vec::new();

    let mut cases: Vec<(String, Buffer, bool)> = vec![
        ("no IOSurface".into(), Buffer::new(yuv, false, false)?, false),
        ("420v as full range".into(), Buffer::new(yuv, false, true)?, true),
        ("420f as limited range".into(), Buffer::new(yuv, true, true)?, false),
        ("size differs from mode".into(), Buffer::new(&pattern::all(W - 2, H)[0], false, true)?, false),
    ];
    for (name, code) in [("BGRA", b"BGRA"), ("10-bit x420", b"x420"), ("4:4:4 444v", b"444v")] {
        cases.push((format!("format {name}"), Buffer::empty(W, H, fourcc(code), true)?, false));
    }
    cases.push(("odd size".into(),
                Buffer::empty(W - 1, H - 1, fourcc(b"420v"), true)?, false));

    for (name, buffer, full) in &cases {
        let before = counts();
        let retains = buffer.retains();
        let status = metal.import(buffer.0, *full);
        let after = counts();
        seen.push(format!("{name}={}", status_name(status)));
        println!("  faults {name:<24} status={status} ({}) {}", status_name(status), metal.error());
        if status != FORMAT && status != IMPORT {
            bad.push(format!("{name}: status {status} ({}), want FORMAT or IMPORT", status_name(status)));
        }
        if after.owners_created != before.owners_created {
            bad.push(format!("{name}: created an owner"));
        }
        if buffer.retains() != retains {
            bad.push(format!("{name}: retain count {retains} -> {}", buffer.retains()));
        }
        if status == OK {
            metal.reset();
        }
    }
    // The same odd picture against an odd mode, if open accepts one.
    match Metal::open(&screen, W - 1, H - 1, false) {
        Ok(odd) => {
            let status = odd.import(cases.last().unwrap().1.0, false);
            println!("  faults odd size, odd mode      status={status} ({})", status_name(status));
            if status != FORMAT && status != IMPORT {
                bad.push(format!("odd size with odd mode: status {status}"));
            }
        }
        Err(e) => println!("  faults odd mode refused by open: {e}"),
    }

    // Failures must have returned their permits: more than four of them have
    // happened, and a good import still works.
    let good = Buffer::new(yuv, false, true)?;
    let before = counts();
    metal.must_import(good.0, false)?;
    // An occupied pending slot is rejected.
    let second = Buffer::new(yuv, false, true)?;
    let status = metal.import(second.0, false);
    if status != STATE {
        bad.push(format!("import over a pending picture: {status} ({}), want STATE", status_name(status)));
    }
    if second.retains() != 1 {
        bad.push("rejected second import kept a retain".into());
    }
    if counts().owners_created != before.owners_created + 1 {
        bad.push("rejected second import created an owner".into());
    }
    metal.reset();
    drained()?;
    if good.retains() != 1 {
        bad.push(format!("reset left retain count {}", good.retains()));
    }
    // Reset dropped the pending picture, so there is nothing to draw.
    let mut status = OK;
    screen.render(W, H, || {
        status = metal.draw(&screen, None);
        Ok(())
    })?;
    if status != STATE {
        bad.push(format!("draw with nothing pending: {status} ({}), want STATE", status_name(status)));
    }
    let end = counts();
    if end.owners_created != end.owners_destroyed {
        bad.push(format!("owners unbalanced: {end:?}"));
    }
    if bad.is_empty() {
        Ok(Measured { error: None, note: seen.join(", ") })
    } else {
        Err(bad.join("; ").into())
    }
}

/// `count` import/draw/present cycles on the window. Returns draws that were OK
/// and NO_PASS; any other status is an error.
fn cycles(screen: &Screen, metal: &Metal, buffers: &[Buffer], count: usize)
          -> Result<(u64, u64), String> {
    let (mut ok, mut no_pass) = (0, 0);
    for i in 0..count {
        let buffer = &buffers[i % buffers.len()];
        metal.must_import(buffer.0, false).map_err(|e| format!("cycle {i}: {e}"))?;
        screen.clear();
        match metal.draw(screen, None) {
            OK => ok += 1,
            NO_PASS => no_pass += 1,
            s => return Err(format!("cycle {i}: draw returned {s} ({}): {}", status_name(s), metal.error())),
        }
        screen.present();
    }
    Ok((ok, no_pass))
}

fn pool(yuv: &Yuv) -> Result<Vec<Buffer>, String> {
    (0..6).map(|_| Buffer::new(yuv, false, true)).collect()
}

// 4
pub fn leases() -> Outcome {
    const CYCLES: usize = 1200;
    let screen = Screen::open(800, 450)?;
    let metal = Metal::open(&screen, W, H, false)?;
    let buffers = pool(&pattern::all(W, H)[0])?;
    drained()?;
    let before = counts();
    let (ok, no_pass) = cycles(&screen, &metal, &buffers, CYCLES)?;
    drained()?;
    let after = counts();
    println!("  leases after {CYCLES} cycles: {after:?}");
    let delta = |f: fn(&Counts) -> u64| f(&after) - f(&before);
    let n = CYCLES as u64;
    let mut bad = Vec::new();
    for (name, got, want) in [
        ("draws OK", ok, n),
        ("NO_PASS", no_pass, 0),
        ("imported", delta(|c| c.imported), n),
        ("drawn", delta(|c| c.drawn), n),
        ("owners_created", delta(|c| c.owners_created), n),
        ("owners_destroyed", delta(|c| c.owners_destroyed), n),
        ("cap_timeouts", delta(|c| c.cap_timeouts), 0),
        ("import_failed", delta(|c| c.import_failed), 0),
    ] {
        if got != want {
            bad.push(format!("{name}={got}, want {want}"));
        }
    }
    if after.owners_created != after.owners_destroyed {
        bad.push("session owners unbalanced".into());
    }
    if after.peak_live > 4 || after.peak_live == 0 {
        bad.push(format!("peak_live={}", after.peak_live));
    }
    if let Some(b) = buffers.iter().find(|b| b.retains() != 1) {
        bad.push(format!("a pixel buffer still has retain count {}", b.retains()));
    }

    // Exhaust all four permits with four pending pictures.
    let holders = (0..4).map(|_| Metal::open(&screen, W, H, false)).collect::<Result<Vec<_>, _>>()?;
    for (holder, buffer) in holders.iter().zip(&buffers) {
        holder.must_import(buffer.0, false).map_err(|e| format!("filling permits: {e}"))?;
    }
    let before = counts();
    let start = Instant::now();
    let status = metal.import(buffers[4].0, false);
    let waited = start.elapsed().as_millis();
    let after = counts();
    println!("  leases fifth import: {status} ({}) after {waited} ms", status_name(status));
    if status != BUSY {
        bad.push(format!("fifth import returned {status} ({}), want BUSY", status_name(status)));
    }
    if !(40..1000).contains(&waited) {
        bad.push(format!("fifth import waited {waited} ms, want about 50"));
    }
    if after.cap_timeouts != before.cap_timeouts + 1 {
        bad.push(format!("cap_timeouts rose by {}", after.cap_timeouts - before.cap_timeouts));
    }
    if after.owners_created != before.owners_created || buffers[4].retains() != 1 {
        bad.push("BUSY import created an owner or kept a retain".into());
    }
    holders[0].reset();
    let status = metal.import(buffers[4].0, false);
    if status != OK {
        bad.push(format!("import after freeing a permit returned {status} ({})", status_name(status)));
    }
    metal.reset();
    drop(holders); // close must release the other three pending pictures
    drained()?;
    let end = counts();
    if end.owners_created != end.owners_destroyed {
        bad.push(format!("owners unbalanced after close: {end:?}"));
    }
    if end.peak_live != 4 {
        bad.push(format!("peak_live={} after holding four", end.peak_live));
    }
    if bad.is_empty() {
        Ok(Measured { error: None, note: format!(
            "{CYCLES} cycles, created={} destroyed={} peak_live={} busy_after={waited}ms",
            end.owners_created, end.owners_destroyed, end.peak_live) })
    } else {
        Err(bad.join("; ").into())
    }
}

// 5
pub fn window() -> Outcome {
    let screen = Screen::open(800, 450)?;
    let metal = Metal::open(&screen, W, H, false)?;
    let buffers = pool(&pattern::all(W, H)[0])?;
    let w = screen.window;
    // Tiling window managers override the size of resizable windows, which
    // would turn the resize steps into no-ops. They leave fixed ones alone.
    unsafe { sys::SDL_SetWindowResizable(w, sys::SDL_bool::SDL_FALSE) };
    screen.pump(700);
    let mut sizes = std::collections::BTreeSet::new();
    let flags = || unsafe { sys::SDL_GetWindowFlags(w) };
    type Step<'a> = (&'a str, Box<dyn Fn()>);
    let steps: Vec<Step> = vec![
        ("start", Box::new(|| {})),
        ("resize small", Box::new(move || unsafe { sys::SDL_SetWindowSize(w, 320, 200) })),
        ("resize large", Box::new(move || unsafe { sys::SDL_SetWindowSize(w, 1400, 900) })),
        ("minimise", Box::new(move || unsafe { sys::SDL_MinimizeWindow(w) })),
        ("restore", Box::new(move || unsafe { sys::SDL_RestoreWindow(w) })),
        ("hide", Box::new(move || unsafe { sys::SDL_HideWindow(w) })),
        ("show", Box::new(move || unsafe { sys::SDL_ShowWindow(w); sys::SDL_RaiseWindow(w) })),
        ("fullscreen", Box::new(move || unsafe {
            sys::SDL_SetWindowFullscreen(w, sys::SDL_WindowFlags::SDL_WINDOW_FULLSCREEN_DESKTOP as u32);
        })),
        ("windowed", Box::new(move || unsafe { sys::SDL_SetWindowFullscreen(w, 0); })),
    ];
    let (mut total_ok, mut total_no_pass) = (0, 0);
    for (name, act) in &steps {
        act();
        // Draw while the change is in progress, and again once it has settled.
        let during = cycles(&screen, &metal, &buffers, 15).map_err(|e| format!("{name}: {e}"))?;
        screen.pump(700);
        let after = cycles(&screen, &metal, &buffers, 15).map_err(|e| format!("{name}: {e}"))?;
        total_ok += during.0 + after.0;
        total_no_pass += during.1 + after.1;
        let (mut ww, mut wh) = (0, 0);
        unsafe { sys::SDL_GetRendererOutputSize(screen.renderer, &mut ww, &mut wh) };
        sizes.insert((ww, wh));
        println!("  window {name:<13} flags={:#06x} output={ww}x{wh} ok={} no_pass={}",
                 flags(), during.0 + after.0, during.1 + after.1);
    }
    drained()?;
    let worst = check_reference(&screen, &metal)?;
    drained()?;
    let end = counts();
    if end.owners_created != end.owners_destroyed || end.peak_live > 4 {
        return Err(format!("owners after the window loop: {end:?}").into());
    }
    verdict(&worst, 1, &format!("draws ok={total_ok} no_pass={total_no_pass}, output sizes {sizes:?}, reference repeated afterwards"))
}

// 6
pub fn hud() -> Outcome {
    let screen = Screen::open(800, 450)?;
    let metal = Metal::open(&screen, W, H, false)?;
    let yuv = &pattern::all(W, H)[0];
    let buffer = Buffer::new(yuv, false, true)?;
    let size = (W + 128, H + 64);
    let dst = Rect { x: 64, y: 32, w: W as u32, h: H as u32 };
    let r = screen.renderer;
    let fill = |x: i32, y: i32, w: i32, h: i32, c: [u8; 4]| unsafe {
        sys::SDL_SetRenderDrawBlendMode(r, if c[3] == 255 {
            sys::SDL_BlendMode::SDL_BLENDMODE_NONE
        } else {
            sys::SDL_BlendMode::SDL_BLENDMODE_BLEND
        });
        sys::SDL_SetRenderDrawColor(r, c[0], c[1], c[2], c[3]);
        sys::SDL_RenderFillRect(r, &sys::SDL_Rect { x, y, w, h });
    };
    // A glyph-like 16x16 texture: opaque yellow checks on transparent.
    let glyph = unsafe {
        let t = Texture(sys::SDL_CreateTexture(r,
            sys::SDL_PixelFormatEnum::SDL_PIXELFORMAT_ARGB8888 as u32,
            sys::SDL_TextureAccess::SDL_TEXTUREACCESS_STATIC as i32, 16, 16));
        if t.0.is_null() {
            return Err(sdl_error().into());
        }
        let pixels: Vec<u32> = (0..256)
            .map(|i| if (i % 16 / 4 + i / 64) % 2 == 0 { 0xffff_ff00 } else { 0 })
            .collect();
        sys::SDL_UpdateTexture(t.0, ptr::null(), pixels.as_ptr().cast(), 64);
        sys::SDL_SetTextureBlendMode(t.0, sys::SDL_BlendMode::SDL_BLENDMODE_BLEND);
        sys::SDL_SetTextureScaleMode(t.0, sys::SDL_ScaleMode::SDL_ScaleModeNearest);
        t
    };
    // Opaque boxes: two in the borders (they need the full-output viewport), one over the picture.
    const BOXES: [(i32, i32, [u8; 4]); 3] =
        [(4, 4, [255, 0, 0, 255]), (740, 400, [0, 255, 0, 255]), (100, 60, [0, 0, 255, 255])];
    const BLEND: Rect = Rect { x: 200, y: 100, w: 120, h: 60 };
    const GLYPH: Rect = Rect { x: 400, y: 200, w: 16, h: 16 };
    const ALPHA: u8 = 128;
    let overlay = || {
        for (x, y, c) in BOXES {
            fill(x, y, 20, 20, c);
        }
        fill(BLEND.x, BLEND.y, BLEND.w as i32, BLEND.h as i32, [255, 255, 255, ALPHA]);
        screen.copy(&glyph, GLYPH)
    };

    // The ordinary SDL frame before any direct drawing.
    let texture = screen.iyuv(yuv, false)?;
    let ordinary = || screen.render(size.0, size.1, || {
        screen.copy(&texture, dst)?;
        overlay()
    });
    let first = ordinary()?;

    let plain = draw_direct(&screen, &metal, &buffer, false, size, Some(dst))?;
    let mut worst = Worst::default();
    worst.scan("picture under HUD", &plain, expected(yuv, false, dst));

    metal.must_import(buffer.0, false)?;
    let with_hud = screen.render(size.0, size.1, || {
        metal.must_draw(&screen, Some(dst))?;
        overlay()
    })?;
    worst.scan("HUD over direct draw", &with_hud, |x, y| {
        for (bx, by, c) in BOXES {
            if inside(Rect { x: bx, y: by, w: 20, h: 20 }, x, y).is_some() {
                return [c[0], c[1], c[2]];
            }
        }
        if inside(BLEND, x, y).is_some() {
            let a = f64::from(ALPHA) / 255.0;
            return plain.rgb(x, y).map(|v| (255.0 * a + f64::from(v) * (1.0 - a)).round() as u8);
        }
        if let Some((gx, gy)) = inside(GLYPH, x, y)
            && (gx / 4 + gy / 4) % 2 == 0
        {
            return [255, 255, 0];
        }
        plain.rgb(x, y)
    });

    let next = ordinary()?;
    let mut after = Worst::default();
    after.scan("next ordinary SDL frame", &next, |x, y| first.rgb(x, y));
    if after.error != 0 {
        return Err(Failure { error: Some(after.error), why: format!("SDL state changed: {}", after.what) });
    }
    drop(texture);
    drained()?;
    verdict(&worst, 1, "boxes, blend and glyph after the direct draw; next SDL frame identical")
}

/// Run under `leaks`: 600 frames, direct or (baseline) ordinary SDL.
pub fn leaks_run(direct: bool) -> ExitCode {
    let run = || -> Result<(), String> {
        let screen = Screen::open(800, 450)?;
        let yuv = &pattern::all(W, H)[0];
        if direct {
            let metal = Metal::open(&screen, W, H, false)?;
            let buffers = pool(yuv)?;
            cycles(&screen, &metal, &buffers, 600)?;
            drained()?;
            println!("leaks-run counts {:?}", counts());
        } else {
            let buffers = pool(yuv)?;
            let texture = screen.iyuv(yuv, false)?;
            for _ in 0..600 {
                screen.clear();
                screen.copy(&texture, full_dst(800, 450))?;
                screen.present();
            }
            drop(buffers);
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

struct Leaks {
    count: u64,
    bytes: u64,
    /// Report lines naming objects this path creates.
    ours: Vec<String>,
}

fn run_leaks(mode: &str) -> Result<Leaks, String> {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    // SIP drops DYLD_* when /usr/bin/leaks starts, so libraries installed as
    // @executable_path/../Frameworks need that layout around the executable.
    let mut staged = None;
    let exe = match env::var_os("DYLD_LIBRARY_PATH") {
        Some(libraries) => {
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            let copy = dir.path().join("MacOS/metal_direct");
            std::fs::create_dir(dir.path().join("MacOS")).map_err(|e| e.to_string())?;
            std::fs::copy(&exe, &copy).map_err(|e| e.to_string())?;
            // Real files: the libraries find each other via @loader_path/../Frameworks.
            let frameworks = dir.path().join("Frameworks");
            std::fs::create_dir(&frameworks).map_err(|e| e.to_string())?;
            for entry in std::fs::read_dir(&libraries).map_err(|e| e.to_string())? {
                let path = entry.map_err(|e| e.to_string())?.path();
                if path.extension().is_some_and(|e| e == "dylib") {
                    std::fs::copy(&path, frameworks.join(path.file_name().unwrap()))
                        .map_err(|e| e.to_string())?;
                }
            }
            staged = Some(dir);
            copy
        }
        None => exe,
    };
    let out = Command::new("/usr/bin/leaks")
        .args(["--atExit", "--"])
        .arg(exe)
        .arg(mode)
        .env("MallocStackLogging", "1")
        .output()
        .map_err(|e| format!("run leaks: {e}"))?;
    drop(staged);
    let text = String::from_utf8_lossy(&out.stdout).into_owned()
        + &String::from_utf8_lossy(&out.stderr);
    if let Some(line) = text.lines().find(|l| l.contains("FAIL leaks child")) {
        return Err(line.into());
    }
    // "Process 123: 2 leaks for 96 total leaked bytes."
    let summary = text.lines()
        .find(|l| l.starts_with("Process ") && l.contains("total leaked bytes"))
        .ok_or_else(|| format!("leaks gave no summary for {mode}: {}",
                               text.lines().rev().take(5).collect::<Vec<_>>().join(" / ")))?;
    let words: Vec<&str> = summary.split_whitespace().collect();
    let number = |i: usize| words.get(i).and_then(|w| w.parse().ok())
        .ok_or_else(|| format!("cannot parse: {summary}"));
    let ours = text.lines()
        .filter(|l| ["ml_metal", "MlMetal", "CVPixelBuffer", "newTextureWithDescriptor"]
            .iter().any(|n| l.contains(n)))
        .map(|l| l.trim().to_string())
        .take(5)
        .collect();
    Ok(Leaks { count: number(2)?, bytes: number(5)?, ours })
}

// 7
pub fn validation() -> Outcome {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let out = Command::new(exe)
        .args(["leases", "window"])
        .env("MTL_DEBUG_LAYER", "1")
        .env("MTL_SHADER_VALIDATION", "1")
        .output()
        .map_err(|e| format!("run under validation: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    for line in stdout.lines().filter(|l| l.starts_with("PASS") || l.starts_with("FAIL")) {
        println!("  under validation: {line}");
    }
    let banner = |l: &str| l.contains("Validation Enabled");
    for layer in ["Metal API Validation Enabled", "Metal GPU Validation Enabled"] {
        if !stderr.lines().any(|l| l.contains(layer)) {
            return Err(format!("no \"{layer}\" line, so that layer was not active").into());
        }
    }
    let noise: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty() && !banner(l)).collect();
    if !noise.is_empty() {
        for line in noise.iter().take(20) {
            println!("  validation stderr: {line}");
        }
        return Err(format!("{} lines of validation output, first: {}", noise.len(), noise[0]).into());
    }
    if !out.status.success() {
        let why = stdout.lines().filter(|l| l.starts_with("FAIL")).collect::<Vec<_>>().join(" / ");
        return Err(format!("leases/window under validation exited {}: {why}", out.status).into());
    }
    let base = run_leaks("leaks-base")?;
    let direct = run_leaks("leaks-run")?;
    let report = format!("leaks: direct={}/{}B, SDL-only baseline={}/{}B",
                         direct.count, direct.bytes, base.count, base.bytes);
    println!("  validation {report}");
    if !direct.ours.is_empty() {
        return Err(format!("{report}; leaks naming this path: {}", direct.ours.join(" / ")).into());
    }
    if direct.count > base.count {
        return Err(format!("{report}; the direct run leaks more than the baseline").into());
    }
    Ok(Measured { error: None, note: format!("leases+window silent under API and shader validation; {report}") })
}
