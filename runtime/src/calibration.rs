//! Launcher-only PyroWave measurements. The child never writes a video profile
//! or launches a stream. Qt owns the operation lifetime and the final commit.
#[allow(unsafe_code)]
mod native;
mod udp;

use crate::control::{Cancellation, Endpoint, Paired, Result, document, field};
use crate::video::Profile;
use std::{io::Read, sync::Arc};

const STEP: u32 = 5_000;
const MAX: u32 = 3_000_000;
const FORMATS: [&str; 4] = [
    "pyrowave10-444-hdr",
    "pyrowave-444",
    "pyrowave10-hdr",
    "pyrowave",
];
const SIZES: [(u32, u32); 4] = [(3840, 2160), (2560, 1440), (1920, 1080), (1280, 720)];

#[derive(Clone, Copy, Debug)]
struct Host {
    codecs: u32,
    fec: u32,
    parity: u32,
    link_mbps: u32,
}

impl Host {
    fn parse(xml: &str, codecs: u32) -> Result<Self> {
        let doc = document(xml)?;
        let root = doc.root_element();
        for name in [
            "PyroWaveWireBudgetVersion",
            "PyroWaveUdpProbeVersion",
            "PyroWaveUdpHandshakeVersion",
            "PyroWaveUdpProbeBurstVersion",
        ] {
            if field(root, name).ok() != Some("1") {
                return Err(
                    "host does not support paired, frame-shaped PyroWave calibration".into(),
                );
            }
        }
        let fec = field(root, "PyroWaveCriticalFecPercentage")?.parse()?;
        let parity = field(root, "PyroWaveMinParityShards")?.parse()?;
        let link_mbps = field(root, "PyroWaveHostLinkMbps")?.parse()?;
        if fec > 100 || parity > 255 || (fec != 0 && parity >= 254) || codecs & 0x7800000 == 0 {
            return Err("host does not advertise usable PyroWave formats and FEC settings".into());
        }
        Ok(Self {
            codecs,
            fec,
            parity,
            link_mbps,
        })
    }
    fn supports(self, format: &str) -> bool {
        Profile::parse(format).is_some_and(|p| self.codecs & p.scm() != 0)
    }
    fn parity(self) -> u32 {
        if self.fec == 0 {
            return 0;
        }
        (1..255)
            .filter_map(|data| {
                let parity = (data * self.fec).div_ceil(100).max(self.parity);
                (data + parity <= 255).then_some(parity)
            })
            .max()
            .unwrap_or(0)
    }
    fn wire(self, image: u32, fps: u32) -> u32 {
        let bytes = image * 125 / fps;
        let packets = (bytes + 8).div_ceil(udp::PACKET - 16) + self.parity();
        let wire = (packets * udp::WIRE * fps).div_ceil(125) + 3572;
        wire.div_ceil(STEP) * STEP
    }
    fn image(self, wire: u32, fps: u32) -> u32 {
        // The benchmark packetizer limits complete coded frames to 1 MiB.
        // Reserve at least one packet for packetization/padding.
        let mut image = ((1024 * 1024 - udp::PACKET) * fps / 125).min(wire) / STEP * STEP;
        while image > 0 && self.wire(image, fps) > wire {
            image -= STEP;
        }
        image
    }
}

// PyroWave author's 35 dB guide at two display heights (the same regression as
// the launcher bitrate control). Not a measured rate. See ui/windows/LICENSE-PyroWave.
fn guide(width: u32, height: u32, fps: u32, fmt: &str) -> u32 {
    let full = fmt.contains("444");
    let coeff = if full {
        [
            719.659360640365,
            51.9223145866537,
            -522.3229212980714,
            104.10383129754959,
            605.6153091742109,
            87.26139899802612,
            -306.13390524230874,
            -110.39755862218644,
        ]
    } else {
        [
            611.9945665176643,
            87.22375978784984,
            -374.2744854882103,
            138.525763156332,
            404.3879014230974,
            -64.04327593791751,
            -194.8035057145124,
            -12.904253458542499,
        ]
    };
    let x = (f64::from((width * height).clamp(921600, 8294400)) * 1e-6).sqrt() - 2.0;
    let b = coeff.into_iter().rev().fold(0.0, |p, c| p * x + c);
    let hdr = if fmt.ends_with("-hdr") { 1.2 } else { 1.0 };
    (b * 8.0 * f64::from(fps) * hdr).floor() as u32
}

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Minimum,
    Recommended,
    Moderate,
    Maximum,
}
impl Target {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "0" => Self::Minimum,
            "1" => Self::Recommended,
            "2" => Self::Moderate,
            "3" => Self::Maximum,
            _ => return Err("invalid PyroWave quality target".into()),
        })
    }
    fn quality(self, guide: u32) -> u32 {
        match self {
            Self::Minimum => (guide / 2 / STEP * STEP).max(STEP),
            _ => guide.div_ceil(STEP) * STEP,
        }
    }
    fn wanted(self, guide: u32, cap: u32) -> u32 {
        if matches!(self, Self::Minimum | Self::Recommended) {
            self.quality(guide).min(cap)
        } else {
            cap
        }
    }
}

fn check(stop: &Cancellation) -> Result<()> {
    if stop.stopped() {
        Err("calibration stopped".into())
    } else {
        Ok(())
    }
}

fn paired(ep: Endpoint, id: &str, stop: &Cancellation) -> Result<(Paired, Host, String)> {
    let host = Paired::open(ep)?;
    let (server, cert, xml) = host.calibration_server(stop)?;
    if id != hex::encode(&server.id) {
        return Err("paired PC no longer matches the selected identity".into());
    }
    server.require_idle()?;
    let caps = Host::parse(&xml, server.codecs)?;
    // Every later operation reauthenticates and compares the exact certificate
    // and budgeting inputs, not just the server's advertised UUID.
    let fields = format!(
        "{id}:{cert}:{}:{}:{}:{}",
        caps.codecs, caps.fec, caps.parity, caps.link_mbps
    );
    let proof = hex::encode(openssl::sha::sha256(fields.as_bytes()));
    Ok((host, caps, proof))
}

fn fps(s: &str) -> Result<u32> {
    let fps = s.parse()?;
    (10..=500)
        .contains(&fps)
        .then_some(fps)
        .ok_or_else(|| "frame-shaped calibration supports 10–500 FPS".into())
}

pub fn command(args: &[&str]) -> Result<()> {
    // Reject builds without a calibration provider before opening a paired
    // host, starting a bandwidth probe or accepting an earlier measurement.
    let provider = native::Provider::open()?;
    let stop = Arc::new(Cancellation::default());
    let token = Arc::clone(&stop);
    // QProcess closes its input pipe to request cancellation. Shutdown wakes
    // an in-flight pinned TLS read; the UDP and native loops also poll stop.
    std::thread::Builder::new()
        .name("calibration-lifetime".into())
        .spawn(move || {
            let _ = std::io::stdin().read(&mut [0u8]);
            token.stop();
        })?;
    match args {
        ["bandwidth", addr, id, rate, quality] => {
            let ep = Endpoint::parse(addr)?;
            let fps = fps(rate)?;
            let quality = Target::parse(quality)?;
            let (host, caps, proof) = paired(ep, id, &stop)?;
            bandwidth(&host, ep, caps, &proof, fps, quality, &stop)
        }
        ["decoder", addr, id, rate, quality, expected, budget] => {
            let fps = fps(rate)?;
            let quality = Target::parse(quality)?;
            let budget = budget.parse::<u32>()?;
            if !(STEP..=MAX).contains(&budget) || budget % STEP != 0 {
                return Err("invalid measured wire budget".into());
            }
            let (_, caps, proof) = paired(Endpoint::parse(addr)?, id, &stop)?;
            if &proof != expected {
                return Err("paired PC or probe capabilities changed; retest bandwidth".into());
            }
            decoder(&provider, caps, fps, quality, budget, &stop)
        }
        ["verify", addr, id, rate, expected, format] => {
            fps(rate)?;
            let (_, caps, proof) = paired(Endpoint::parse(addr)?, id, &stop)?;
            if &proof != expected || !FORMATS.contains(format) || !caps.supports(format) {
                return Err("paired PC or probe capabilities changed; retest bandwidth".into());
            }
            if format.ends_with("-hdr") && !provider.hdr() {
                return Err("HDR display is no longer active".into());
            }
            check(&stop)?;
            println!("verified {proof}");
            Ok(())
        }
        _ => Err("invalid calibration command".into()),
    }
}

fn bandwidth(
    host: &Paired,
    ep: Endpoint,
    caps: Host,
    proof: &str,
    fps: u32,
    target: Target,
    stop: &Cancellation,
) -> Result<()> {
    let guide_wire = FORMATS
        .iter()
        .filter(|fmt| caps.supports(fmt))
        .map(|fmt| caps.wire(target.quality(guide(3840, 2160, fps, fmt)), fps))
        .max()
        .unwrap_or(0);
    let link = caps.link_mbps.saturating_mul(1000);
    let cap = if link == 0 { MAX } else { MAX.min(link) };
    let requested = match target {
        Target::Minimum | Target::Recommended => guide_wire,
        Target::Moderate if link != 0 => (link / 5 * 3).min(MAX) / STEP * STEP,
        _ => cap / STEP * STEP,
    };
    if requested.min(cap) < STEP {
        return Err("advertised link does not reach the minimum probe rate".into());
    }
    let mut high = requested.min(cap) / STEP + 1;
    let mut low = 0;
    let mut next = high - 1;
    // Frame-shaped measurements at an explicit packet pace. Only report a
    // previously passed rate/pace; never interpolate an untested result.
    let pace_for = |rate: u32| {
        (rate + rate / 4)
            .div_ceil(1000)
            .min(if link == 0 { 9999 } else { caps.link_mbps })
            .max(rate.div_ceil(1000))
    };
    let mut passed = None;
    for _ in 0..9 {
        let rate = next * STEP;
        let pace = pace_for(rate);
        println!("probe {rate} {pace}");
        let obs = udp::trial(host, ep, rate, fps, pace, stop)?;
        if obs.passes {
            low = next;
            passed = Some((rate, pace, obs));
        } else {
            high = next;
        }
        if high <= low + 1 {
            break;
        }
        next = (high + low) / 2;
    }
    check(stop)?;
    let (rate, pace, obs) =
        passed.ok_or("no usable frame-shaped UDP budget passed the delivery checks")?;
    // Without an advertised physical rate, use 60% of the confirmed budget
    // for Moderate. The selected pace was tested under the greater load.
    let budget = if target == Target::Moderate && link == 0 {
        rate * 3 / 5 / STEP * STEP
    } else {
        rate
    };
    if caps.image(budget, fps) < STEP {
        return Err("measured wire budget cannot carry a usable PyroWave image rate".into());
    }
    println!(
        "budget {proof} {rate} {budget} {requested} {pace} {} {}",
        obs.received, obs.expected
    );
    Ok(())
}

fn decoder(
    provider: &native::Provider,
    caps: Host,
    fps: u32,
    quality: Target,
    budget: u32,
    stop: &Cancellation,
) -> Result<()> {
    let hdr = provider.hdr();
    for (row, (w, h)) in SIZES.into_iter().enumerate() {
        for (col, fmt) in FORMATS.into_iter().enumerate() {
            check(stop)?;
            let cell = row * 4 + col;
            if fmt.ends_with("-hdr") && !hdr {
                println!("cell {cell} unavailable hdr");
                continue;
            }
            if !caps.supports(fmt) {
                println!("cell {cell} unavailable host");
                continue;
            }
            println!("testing {cell}");
            let guide = guide(w, h, fps, fmt);
            let image = quality.wanted(guide, caps.image(budget, fps));
            if image < STEP {
                println!("cell {cell} unavailable budget");
                continue;
            }
            let profile = Profile::parse(fmt).unwrap();
            let measure = |image| provider.measure(profile, w, h, fps, image, stop);
            let Ok(mut cost) = measure(image) else {
                check(stop)?;
                println!("cell {cell} unavailable decoder");
                continue;
            };
            let mut selected = image;
            // If overloaded at the target, try half the guide (or half the
            // cap); keep the original measured result selectable otherwise.
            if cost * f64::from(fps) > 1.0 {
                let lower = Target::Minimum.quality(guide).min(image / 2 / STEP * STEP);
                if lower >= STEP
                    && let Ok(smaller) = measure(lower)
                    && smaller * f64::from(fps) <= 1.0
                {
                    selected = lower;
                    cost = smaller;
                }
            }
            check(stop)?;
            let load = cost * f64::from(fps);
            let tier = if load <= 0.6 {
                0
            } else if load <= 0.8 {
                1
            } else if load <= 1.0 {
                2
            } else {
                3
            };
            let quality_label = if selected >= quality.quality(guide) && selected == image {
                0
            } else if selected >= Target::Minimum.quality(guide) {
                1
            } else {
                2
            };
            println!(
                "cell {cell} measured {} {selected} {tier} {quality_label} {:.3}",
                caps.wire(selected, fps),
                cost * 1000.0
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(any(windows, linux_pyrowave)))]
    #[test]
    fn unavailable_build_rejects_all_stages_before_host_lookup() {
        for args in [
            &["bandwidth", "", "", "60", "1"][..],
            &["decoder", "", "", "60", "1", "", "5000"],
            &["verify", "", "", "60", "", "pyrowave"],
        ] {
            let error = command(args).unwrap_err();
            assert!(error.to_string().contains("unsupported by this build"));
        }
    }

    #[cfg(linux_pyrowave)]
    #[test]
    fn linked_provider_requires_hdr_evidence_and_honors_cancellation() {
        let provider = native::Provider::open().unwrap();
        assert!(!provider.hdr());
        let stop = Cancellation::default();
        stop.stop();
        let profile = Profile::parse("pyrowave").unwrap();
        let result = provider.measure(profile, 1280, 720, 60, 100_000, &stop);
        assert_eq!(result.unwrap_err().to_string(), "calibration stopped");
    }

    #[cfg(linux_pyrowave)]
    #[test]
    #[ignore = "requires a Vulkan device with PyroWave encode and decode support"]
    fn measure_one_local_decode_workload() -> Result<()> {
        let provider = native::Provider::open()?;
        let profile = Profile::parse("pyrowave").unwrap();
        let stop = Cancellation::default();
        let seconds = provider.measure(profile, 1280, 720, 60, 100_000, &stop)?;
        eprintln!("PyroWave 720p 4:2:0 decoder p99 {:.3} ms", seconds * 1000.0);
        Ok(())
    }

    #[test]
    fn image_budget_includes_fec_headers_and_reserve_and_never_exceeds_wire() {
        let host = Host {
            codecs: 0x7800000,
            fec: 20,
            parity: 2,
            link_mbps: 1000,
        };
        assert_eq!(host.parity(), 43);
        assert!(host.wire(100_000, 60) > 115_000);
        for fps in [10, 60, 120, 500] {
            for wire in (STEP..=MAX).step_by(STEP as usize) {
                let image = host.image(wire, fps);
                assert_eq!(image % STEP, 0);
                assert!(image == 0 || host.wire(image, fps) <= wire);
                assert!(image * 125 / fps <= 1024 * 1024 - udp::PACKET);
            }
        }
    }
}
