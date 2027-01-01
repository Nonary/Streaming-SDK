use super::*;
use CaptureRoute::*;

const WGC: WindowsRoute = WindowsRoute(WindowsGraphicsCapture);
const DXGI: WindowsRoute = WindowsRoute(DesktopDuplication);
const NORMAL: Observation = Observation {
    switched: false,
    secure: Some(false),
    saver: Some(false),
};
const SAVER: Observation = Observation {
    saver: Some(true),
    ..NORMAL
};
const SECURE: Observation = Observation {
    secure: Some(true),
    ..NORMAL
};

#[test]
fn saver_requires_confirmation_survives_unknown_and_refreshes_after_failed_attempt() {
    let t = Instant::now();
    let mut r = Recovery::new(WGC, false, NORMAL, t);
    assert_eq!(r.observe(t, SAVER), None);
    assert_eq!(r.observe(t + POLL, Observation::default()), None);
    assert_eq!(r.observe(t + POLL * 2, SAVER), None);
    let start = t + POLL * 3;
    let event = r.observe(start, SAVER);
    assert_eq!(r.plan(start, true, event), Some((DXGI, Reason::Saver)));
    assert_eq!(r.observe(start + POLL, SAVER), None);
    let expired = start + OBSERVATION_LEASE + POLL * 2;
    assert_eq!(r.observe(expired, Observation::default()), None);
    assert!(!r.saver.holding(expired));
    assert_eq!(r.observe(expired + POLL, SAVER), None);
    assert_eq!(r.observe(expired + POLL * 2, NORMAL), None);
    let exit = expired + POLL * 3;
    let event = r.observe(exit, NORMAL);
    assert_eq!(r.plan(exit, true, event), Some((WGC, Reason::Refresh)));
    assert_eq!(r.observe(exit + POLL, NORMAL), None);
    assert_eq!(r.observe(exit + POLL * 2, SAVER), None);
    assert_eq!(r.observe(exit + POLL * 3, SAVER), None);
    assert!(!r.saver.episode);
}

#[test]
fn startup_saver_and_secure_desktop_hold_duplication_only_in_this_session() {
    let t = Instant::now();
    let mut r = Recovery::new(DXGI, false, SAVER, t);
    let mut other = Recovery::new(WGC, true, NORMAL, t);
    assert!(r.saver.holding(t));
    assert_eq!(r.observe(t + POLL, SECURE), Some(Reason::Secure));
    assert_eq!(r.observe(t + COOLDOWN, Observation::default()), None);
    assert_eq!(r.plan(t + COOLDOWN, true, None), None);
    assert_eq!(
        r.plan(t + COOLDOWN, false, None),
        Some((DXGI, Reason::Failure))
    );
    assert_eq!(
        other.plan(t + COOLDOWN, true, None),
        Some((DXGI, Reason::Restore))
    );
    let exit = t + COOLDOWN + POLL;
    assert_eq!(r.observe(exit, NORMAL), Some(Reason::Secure));
    assert_eq!(r.plan(exit + DESKTOP_GRACE - POLL, true, None), None);
    r.observe(exit + DESKTOP_GRACE, NORMAL);
    assert_eq!(
        r.plan(exit + DESKTOP_GRACE, true, None),
        Some((WGC, Reason::Restore))
    );
}

#[test]
fn errors_switch_immediately_and_stalls_require_independent_confirmation_in_the_same_layout() {
    for (from, to) in [
        (WGC, DXGI),
        (DXGI, WGC),
        (
            WindowsRoute(DesktopDuplicationCpu),
            WindowsRoute(WindowsGraphicsCaptureCpu),
        ),
        (
            WindowsRoute(WindowsGraphicsCaptureHdr),
            WindowsRoute(DesktopDuplicationHdr),
        ),
    ] {
        let t = Instant::now();
        let mut r = Recovery::new(from, from.duplication(), NORMAL, t);
        assert_eq!(r.plan(t, false, None), Some((to, Reason::Failure)));
        assert_eq!(r.plan(t + STALL, true, None), None);
        r.replayed = true;
        assert_eq!(r.plan(t + STALL - POLL, true, None), None);
        assert_eq!(r.plan(t + STALL, true, None), Some((to, Reason::Stale)));
        let mut fallback = Recovery::new(to, from.duplication(), NORMAL, t);
        assert_eq!(fallback.plan(t + COOLDOWN - POLL, true, None), None);
        assert_eq!(
            fallback.plan(t + COOLDOWN, true, None),
            Some((from, Reason::Restore))
        );
    }
}

pub(in crate::moonlight::media::windows) fn recover_plugin(
    active: WindowsRoute,
    logger: &Logger,
    display: &DisplayHold,
    retained: &CaptureRetention,
    hooks: &Bindings,
    desktop: &DesktopCapture,
) -> (CaptureLayer<SessionFrame>, SessionFrame) {
    let source = Source {
        logger,
        display,
        retained,
        hooks,
        desktop,
        config: config(display.mode),
    };
    let start = Instant::now();
    let mut recovery = Recovery::new(active, false, NORMAL, start);
    let mut failed = false;
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "plugin did not recover"
        );
        match recovery.advance(source, false, false, Instant::now(), None) {
            Ok(Update::Keep) => thread::sleep(Duration::from_millis(5)),
            Err(LayerError::Provider("capture", error)) if !failed => {
                assert!(
                    error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::Unsupported)
                );
                failed = true;
            }
            Ok(Update::Switch(replacement)) => {
                assert!(failed);
                assert_eq!(recovery.active.0, CaptureRoute::Gdi);
                return *replacement;
            }
            Err(error) => panic!("unexpected recovery failure: {error:?}"),
            _ => panic!("inactive provider cannot be retired"),
        }
    }
}

fn config(mode: crate::moonlight::Mode) -> Config {
    Config {
        mode,
        encoding_millihz: None,
        bitrate_bps: 7_000_000,
        packet_size: 1024,
        min_fec: 1,
        fec_percentage: 10,
        ping_token: [0; 16],
        connect_data: 1,
        audio_duration_ms: 5,
        audio_encrypted: false,
        haptics_pcm: false,
        capture_timing: false,
        delivery_reports: false,
        hdr_requested: false,
        rtx_hdr: None,
        video: Default::default(),
        pyrowave: None,
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop with WGC and DXGI"]
fn live_recovery_uses_real_providers_for_injected_desktop_changes_and_stalls() {
    let logger = Logger::stderr("capture-recovery");
    let input = desktop::observe();
    eprintln!("Windows input desktop {input:?}");
    assert_eq!(input.secure, Some(false));
    let output = CaptureOutput::select(None, &logger).unwrap();
    let mode = crate::moonlight::Mode {
        width: output.width,
        height: output.height,
        fps: 60,
    };
    let config = config(mode);
    let mut display = DisplayHold::fixture(mode, logger.clone());
    display.output = Some(output);
    let retained = Arc::new(VideoLayer::start(|| Ok(KeepFrame)).unwrap());
    let hooks = Bindings::default();
    let desktop = DesktopCapture::default();
    let source = Source {
        desktop: &desktop,
        logger: &logger,
        display: &display,
        retained: &retained,
        hooks: &hooks,
        config,
    };
    let t = Instant::now();
    let mut recovery = Recovery::new(WGC, false, NORMAL, t);
    let mut layer = Some(
        WGC.open(&logger, &display, &retained, &hooks, &desktop)
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < deadline);
        if let Some(frame) = layer
            .as_ref()
            .unwrap()
            .request_frame()
            .unwrap()
            .wait_timeout(FRAME_WAIT)
            .unwrap()
        {
            assert!(matching_frame(&frame, config));
            frame.frame.validate().unwrap();
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    // Use the actual recovery worker and actual first GPU frames. Only the
    // desktop observations and the age of the outstanding request are injected.
    let mut switch = |r: &mut Recovery, at, event: Option<Reason>, expected| {
        let end = Instant::now() + Duration::from_secs(4);
        let mut event = event;
        loop {
            assert!(Instant::now() < end, "no switch to {expected:?}");
            match r
                .advance(source, layer.is_some(), false, at, event.take())
                .unwrap()
            {
                Update::Keep => thread::sleep(Duration::from_millis(5)),
                Update::Retire => drop(layer.take()),
                Update::Switch(replacement) => {
                    let (next, frame) = *replacement;
                    assert_eq!(r.active, expected);
                    assert!(!frame.replay);
                    assert!(matching_frame(&frame, config));
                    frame.frame.validate().unwrap();
                    assert_eq!(frame.frame.dimensions(), (mode.width, mode.height));
                    eprintln!(
                        "confirmed {:?} {:?} timestamp={}",
                        r.active,
                        frame.frame.dimensions(),
                        frame.timestamp_ns
                    );
                    layer = Some(next);
                    break;
                }
            }
        }
    };
    assert_eq!(recovery.observe(t, SAVER), None);
    let event = recovery.observe(t + POLL, SAVER);
    switch(&mut recovery, t + POLL, event, DXGI);
    assert_eq!(recovery.observe(t + POLL * 2, NORMAL), None);
    let event = recovery.observe(t + POLL * 3, NORMAL);
    switch(&mut recovery, t + POLL * 3, event, WGC);
    let now = t + COOLDOWN;
    let event = recovery.observe(now, SECURE);
    switch(&mut recovery, now, event, DXGI);
    let event = recovery.observe(now + POLL, NORMAL);
    switch(&mut recovery, now + POLL, event, DXGI);
    let returned = now + POLL + DESKTOP_GRACE;
    let event = recovery.observe(returned, NORMAL);
    switch(&mut recovery, returned, event, WGC);
    recovery.pending_since = Some(returned);
    assert!(matches!(
        recovery
            .advance(source, true, true, returned + STALL, None)
            .unwrap(),
        Update::Retire
    ));
    drop(layer.take());
    let advance = |r: &mut Recovery, at, active| {
        let end = Instant::now() + Duration::from_secs(4);
        loop {
            assert!(Instant::now() < end);
            if let Update::Switch(replacement) = r.advance(source, active, false, at, None).unwrap()
            {
                let (next, frame) = *replacement;
                frame.frame.validate().unwrap();
                return next;
            }
            thread::sleep(Duration::from_millis(5));
        }
    };
    let dxgi = advance(&mut recovery, returned + STALL, false);
    assert_eq!(recovery.active, DXGI);
    let wgc = advance(&mut recovery, returned + STALL + COOLDOWN, true);
    assert_eq!(recovery.active, WGC);
    drop(dxgi);
    drop(wgc);
}

#[test]
fn brief_desktop_switch_between_probes_rebinds_then_observes_grace() {
    let now = Instant::now();
    let mut r = Recovery::new(WGC, false, NORMAL, now);
    let event = r.observe(
        now,
        Observation {
            switched: true,
            ..NORMAL
        },
    );
    assert_eq!(r.plan(now, true, event), Some((DXGI, Reason::Secure)));
    assert!(r.forced(now + DESKTOP_GRACE - POLL));
    assert!(!r.forced(now + DESKTOP_GRACE));
}

#[test]
fn empty_requests_retire_only_after_the_deadline_and_a_failed_probe_keeps_the_live_worker() {
    let now = Instant::now();
    let logger = Logger::stderr("capture-recovery-test");
    let config = config(crate::moonlight::Mode {
        width: 640,
        height: 480,
        fps: 60,
    });
    let display = DisplayHold::fixture(config.mode, logger.clone());
    let retained = Arc::new(VideoLayer::start(|| Ok(KeepFrame)).unwrap());
    let hooks = Bindings::default();
    let desktop = DesktopCapture::default();
    let source = Source {
        desktop: &desktop,
        logger: &logger,
        display: &display,
        retained: &retained,
        hooks: &hooks,
        config,
    };
    let mut r = Recovery::new(DXGI, false, NORMAL, now);
    let (send, result) = mpsc::channel();
    r.probe = Some(Probe {
        route: WGC,
        reason: Reason::Restore,
        result,
        cancel: Arc::new(AtomicBool::new(false)),
    });
    send.send(Err(LayerError::TimedOut("capture"))).unwrap();
    assert!(matches!(
        r.advance(source, true, false, now, None),
        Ok(Update::Keep)
    ));
    assert_eq!(r.active, DXGI);
    assert!(r.probe.is_none());
    r.empty(now);
    r.empty(now + POLL);
    assert!(matches!(
        r.advance(source, true, false, now + STALL - POLL, None),
        Ok(Update::Keep)
    ));
    assert!(matches!(
        r.advance(source, true, false, now + STALL, None),
        Ok(Update::Retire)
    ));
}
