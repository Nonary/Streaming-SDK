//! Hardware-only cross-process check. Only the final test assertion maps
//! pixels. All three production stages use D3D11 native resources.
use super::super::{Mode, Sink, Source, wrap_frame};
use super::*;
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use streaming_host_sdk::{
    encoder::{ColorInfo, NativeResource, NativeSync},
    logging::Logger,
    stream::shared_texture::FORMAT,
};

fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(4);
    loop {
        if let Some(v) = poll() {
            return v;
        }
        assert!(Instant::now() < end, "D3D11 exchange timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "requires hardware D3D11 and TSUKI_DXGI_PROBE built from Tsuki client/native/tests/dxgi_local.c"]
fn hosted_d3d11_roundtrip() -> io::Result<()> {
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>()? };
    let luid = unsafe { factory.EnumAdapters1(0)?.GetDesc1()?.AdapterLuid };
    let adapter: Arc<str> =
        format!("dxgi:{:08x}:{:08x}", luid.HighPart as u32, luid.LowPart).into();
    let (dev, ctx) = device(&adapter)?;
    let source = Source::new(640, 480, adapter.clone())?;
    let log = Logger::stderr("local-d3d11-test");
    let proof = crate::identity::hash(&[&source.viewer.key, b"fixture"]);
    let mut child = Command::new(std::env::var_os("TSUKI_DXGI_PROBE").expect("TSUKI_DXGI_PROBE"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&source.viewer.port.to_le_bytes())?;
    stdin.write_all(&proof)?;
    drop(stdin);
    let mut ready = [0];
    child.stdout.take().unwrap().read_exact(&mut ready)?;
    assert_eq!(ready, [1]);
    let grant = source.attach("fixture", Mode::parse("640x480x60").unwrap(), log.clone())?;
    let layout = D3D11_TEXTURE2D_DESC {
        Width: 640,
        Height: 480,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32,
        ..Default::default()
    };
    let pixels = vec![0xffff0000u32; 640 * 480];
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: 640 * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    unsafe {
        dev.CreateTexture2D(&layout, Some(&data), Some(&mut texture))?;
        ctx.Flush()
    };
    let texture = texture.unwrap();
    let handle = unsafe {
        texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
            None,
            DXGI_SHARED_RESOURCE_READ.0,
            PCWSTR::null(),
        )?
    };
    let owner = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle.0) });
    let input = |sequence| {
        EncoderFrame::Native(NativeFrame {
            width: 640,
            height: 480,
            format: FORMAT,
            color: Some(ColorInfo::default()),
            subresource_index: 0,
            sequence,
            timestamp_ns: sequence * 1000,
            resource: NativeResource::new(
                NonZeroUsize::new(handle.0 as usize).unwrap(),
                NativeSync::Ready,
                owner.clone(),
            ),
        })
    };
    // Optionally verify an actual hardware bitstream as well as the pixels.
    let readback = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = readback.clone();
    let scope =
        streaming_host_sdk::lifecycle::ProviderScope::new(Logger::with_diagnostics(move |event| {
            let streaming_host_sdk::logging::Diagnostic::Warning(warning) = event else {
                return Ok(());
            };
            if warning.outcome.contains("readback") {
                observed.store(true, std::sync::atomic::Ordering::Release);
            }
            eprintln!("encoder warning: {}", warning.outcome);
            Ok(())
        }));
    let mut encoder = std::env::var_os("TSUKI_DXGI_AMF").map(|_| {
        use streaming_host_encode::amf::{ID, NativeAmf};
        use streaming_host_sdk::encoder::{
            Codec, EncoderConfig, EncoderProvider, FrameKind, FrameRate,
        };
        let mut config = EncoderConfig::new(
            Codec::H264,
            640,
            480,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            4_000_000,
            FrameKind::Native(FORMAT),
        );
        config.adapter = Some(adapter.to_string());
        NativeAmf.open(ID, &config, &scope.context()).unwrap()
    });
    let sink = Sink::open(
        &grant,
        &input(0),
        &adapter,
        log,
        Instant::now() + Duration::from_secs(5),
    )?;
    assert!(source.poll().is_none());
    for seq in 0..=3 {
        assert!(sink.offer(wrap_frame(input(seq), Some(adapter.clone()))));
        if seq == 0 {
            // The viewer skipped the first presentation. Never expose it.
            wait_for(|| sink.available().then_some(()));
            assert!(source.poll().is_none());
            continue;
        }
        let output = wait_for(|| source.poll().flatten());
        assert!(!sink.available());
        assert!(matches!(source.poll(), Some(None)));
        let EncoderFrame::Native(frame) = output.frame else {
            panic!("expected native texture")
        };
        assert_eq!((frame.sequence, frame.timestamp_ns), (seq, seq * 1000));
        if seq == 3
            && let Some(encoder) = encoder.as_mut()
        {
            let status = encoder.submit(EncoderFrame::Native(frame)).unwrap();
            assert!(matches!(
                status,
                streaming_host_sdk::encoder::SubmitResult::Accepted
            ));
            let unit = wait_for(|| encoder.poll().unwrap());
            assert!(unit.keyframe && unit.sequence == seq && !unit.bytes.is_empty());
            assert!(!readback.load(std::sync::atomic::Ordering::Acquire));
            eprintln!("AMF encoded a {} byte H.264 keyframe", unit.bytes.len());
            encoder.cleanup().unwrap();
            wait_for(|| sink.available().then_some(()));
            continue;
        }
        if seq != 2 {
            // Use the same import and synchronization as a native encoder.
            let NativeSync::WindowsKeyedMutex {
                acquire_key,
                release_key,
            } = frame.resource.synchronization()
            else {
                panic!("missing keyed mutex")
            };
            let result = unsafe {
                dev.cast::<ID3D11Device1>()?
                    .OpenSharedResource1::<ID3D11Texture2D>(HANDLE(
                        frame.resource.handle().get() as _
                    ))?
            };
            let mutex = result.cast::<IDXGIKeyedMutex>()?;
            assert!(acquire(&mutex, acquire_key, 250)?);
            let mut check = None;
            let staging = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                MiscFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..layout
            };
            unsafe {
                dev.CreateTexture2D(&staging, None, Some(&mut check))?;
                let check = check.unwrap();
                ctx.CopyResource(&check, &result);
                mutex.ReleaseSync(release_key)?;
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&check, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 8).to_owned();
                ctx.Unmap(&check, 0);
                eprintln!("returned BGRA pixels {row:?}");
                assert_eq!(&row[..3], &[255, 0, 0], "drawn blue overlay");
                assert!(
                    row[4..7].iter().all(|c| (53..=55).contains(c)),
                    "red converted to gray"
                );
            }
        }
        drop(frame);
        wait_for(|| sink.available().then_some(()));
    }
    drop(sink);
    assert!(child.wait()?.success());
    wait_for(|| source.poll().is_none().then_some(()));
    Ok(())
}
