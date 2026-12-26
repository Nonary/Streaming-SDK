use stream_compat::{
    Video, controller,
    offer::{Framing, HERMES, Request},
    video::{Frame, LOST, RECORD_START},
};
const PYRO: &str = "a=rtpmap:99 PYROWAVE/90000\r\n";
const VIBE: &str =
    "s=Amaterasu\r\na=rtpmap:99 PYROWAVE/90000\r\na=x-ss-pyrowave.bitstream:186f0393\r\n";
const FOUNDATION: &str = "a=x-ss-pyrowave.protocolVersion:2\r\na=x-ss-pyrowave.bitstreamVersion:2\r\na=x-ss-pyrowave.payloadVersion:3\r\na=x-ss-pyrowave.capabilityFlags:2047\r\na=x-ss-pyrowave.maxPacketSize:65536\r\n";
fn request() -> Request {
    Request {
        codecs: 0x0080_0000,
        ..Request::default()
    }
}
#[test]
fn shared_hosts_require_current_launch_evidence() {
    let r = request();
    assert!(
        r.select(&format!("{PYRO}a=rtpmap:099 AV1/90000\r\n"))
            .is_err()
    );
    assert!(r.select("a=rtpmap:99 AV1/90000\r\n").is_err());
    assert!(r.select(&format!("{PYRO}{PYRO}")).is_err());
    assert!(r.select(&VIBE.replace("186f0393", "other")).is_err());
    assert!(r.select(&format!("s=Amaterasu\r\n{PYRO}")).is_err());
    assert!(
        r.select(&format!("{VIBE}a=x-ss-pyrowave.bitstream:186f0393\r\n"))
            .is_err()
    );
    for sdp in [VIBE, PYRO] {
        let (a, body) = r.announce(sdp).unwrap();
        assert_eq!((a.format, a.framing), (3, Framing::Records));
        assert!(body.contains("pyrowaveAdaptiveFec:0 "));
        assert!(body.contains("pyrowaveFeatures:1 "));
        assert!(!body.contains("Compression"));
    }
    let legacy = Request { legacy: true, ..r };
    assert!(legacy.select("a=rtpmap:99 AV1/90000").is_err());
    let compressed = Request {
        compression: true,
        ..r
    };
    let (_, lines) = compressed.announce(PYRO).unwrap();
    assert!(lines.contains("pyrowaveFeatures:9 "));
    assert!(lines.contains("pyrowaveCompression:1 "));
    let (a, body) = legacy.announce("s=Sunshine\r\n").unwrap();
    assert_eq!(a.framing, Framing::LengthPrefixed);
    assert_eq!(body.lines().count(), 1);
    assert!(legacy.select("s=Amaterasu\r\n").is_err());
}
#[test]
fn profile_tokens_and_payload_types_have_host_specific_meanings() {
    let r = request();
    let polaris = format!(
        "{PYRO}a=fmtp:99 pyrowave-186f0393-sdr420-v1 pyrowave-186f0393-hdr2020pq420-v1\r\n"
    );
    let hdr = Request {
        codecs: 0x02000000,
        ten: true,
        hdr: true,
        ..r
    };
    assert_eq!(r.select(&polaris).unwrap().framing, Framing::Complete);
    assert_eq!(hdr.select(&polaris).unwrap().framing, Framing::Complete);
    assert!(
        r.select(&polaris.replace("sdr420-v1", "sdr420-v12"))
            .is_err()
    );
    assert!(hdr.select(&polaris.replace("hdr2020pq", "sdr")).is_err());
    let hermes = PYRO.replace("99", "98");
    assert!(r.select(&hermes).is_err());
    let h = Request {
        codecs: HERMES,
        ..r
    };
    let (a, body) = h.announce(&hermes).unwrap();
    assert_eq!((a.format, a.framing), (64, Framing::Complete));
    assert_eq!(body.lines().count(), 1);
    assert!(h.select(PYRO).is_err());
}
#[test]
fn payload_and_mask_collisions_do_not_switch_codecs() {
    let hermes = "a=rtpmap:98 AV1/90000\r\na=rtpmap:98 PYROWAVE/90000\r\n";
    let r = Request {
        codecs: HERMES,
        ..request()
    };
    assert_eq!(r.select(hermes).unwrap().format, 64);
    for bad in [
        hermes.replace("AV1", "H264"),
        hermes.replace("PYROWAVE", "AV1"),
        hermes.repeat(2),
    ] {
        assert!(r.select(&bad).is_err());
    }
    for ten in [false, true] {
        for full in [false, true] {
            let viple = Request {
                codecs: 0x0100_0000 << (u32::from(ten) + 2 * u32::from(full)),
                ten,
                full,
                ..request()
            };
            let offer = PYRO.replace("99", "100");
            let (answer, lines) = viple.announce(&offer).unwrap();
            assert_eq!((answer.format, answer.framing), (3, Framing::Complete));
            assert_eq!(lines.lines().count(), 1);
            assert!(Request { ten: !ten, ..viple }.select(&offer).is_err());
        }
    }
    let token = format!("{PYRO}a=fmtp:99 pyrowave-186f0393-hdr2020pq420-v1\r\n");
    let hdr = Request {
        codecs: 0x0380_0000,
        ten: true,
        hdr: true,
        full: true,
        ..request()
    };
    assert!(hdr.select(&token).unwrap().full_range);
    assert!(
        Request {
            codecs: 0x0280_0000,
            ..hdr
        }
        .select(&token)
        .is_err()
    );
}

#[test]
fn pyrolight_versions_and_hybrid_offers_preserve_the_profile() {
    let offer = format!(
        "{VIBE}a=x-ss-pyrowave.version:1\r\na=x-ss-pyrowave.dialects:native-wire-v1 record-framed\r\na=x-ss-pyrowave.announceFormat:100\r\na=x-ss-pyrowave.profiles:420-sdr8 444-hdr10\r\n"
    );
    let r = Request {
        codecs: 0x4800_0000,
        ..request()
    };
    let (answer, lines) = r.announce(&format!("{offer}{FOUNDATION}")).unwrap();
    assert_eq!((answer.format, answer.framing), (100, Framing::Records));
    assert!(lines.contains("pyrowave.dialect:record-framed"));
    assert!(!lines.contains("pyrowave.version:"));
    assert!(
        Request {
            full: true,
            ten: true,
            hdr: true,
            ..r
        }
        .select(&offer)
        .is_ok()
    );
    let legacy = Request {
        codecs: 0x1000_0000,
        ..r
    };
    let native = offer
        .replace(" record-framed", "")
        .replace("Format:100", "Format:16");
    let (a, lines) = legacy.announce(&native).unwrap();
    assert_eq!((a.format, a.framing), (16, Framing::Complete));
    assert!(lines.contains("pyrowave.version:1"));
    assert!(lines.contains("pyrowave.dialect:native-wire-v1"));
    assert!(!lines.contains("Adaptive"));
    for bad in [
        offer.replace("version:1", "version:2"),
        offer.replace("420-sdr8", "444-sdr8"),
        offer.replace("186f0393", "186f0394"),
        offer.replace("Format:100", "Format:64"),
        offer.replace("native-wire-v1 record-framed", "future"),
        format!("{offer}a=x-ss-pyrowave.version:1\r\n"),
    ] {
        assert!(r.select(&bad).is_err());
    }
}

#[test]
fn helios_reassembles_variable_packets_across_wrap_and_discards_incomplete_pictures() {
    let offer = format!("{PYRO}a=fmtp:99 version=1\r\n");
    let (a, lines) = request().announce(&offer).unwrap();
    assert_eq!((a.format, a.framing), (3, Framing::Helios));
    assert!(lines.contains("pyrowave.packetSize:976"));
    assert!(
        request()
            .select(&offer.replace("version=1", "version=2"))
            .is_err()
    );
    let mut v = Video::new(Some(a.framing), 1024, false).unwrap();
    let mut frames = Vec::new();
    let mut starts = Vec::new();
    for (id, i) in [
        (u32::MAX, 0),
        (u32::MAX, 2),
        (0, 2),
        (0, 0),
        (0, 0),
        (0, 1),
        (0, 2),
        (u32::MAX, 1),
    ] {
        let mut p = datagram(id, i, 0);
        p[12] = 14;
        p[25] = 0;
        p[26] = 16;
        p.truncate(32);
        p.extend(vec![i as u8; 4 * (1 + i as usize)]);
        v.push(&p, 10, None, |id, _| starts.push(id), |f| frames.push(f));
    }
    assert_eq!(starts, [u32::MAX, 0]);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].processing, 14);
    assert_eq!(
        frames[0].data,
        [vec![0; 4], vec![1; 8], vec![2; 12]].concat()
    );
}

fn datagram(id: u32, i: u16, critical: u8) -> Vec<u8> {
    let mut p = vec![0; 272];
    p[0] = 0x90;
    p[2..4].copy_from_slice(&i.wrapping_sub(1).to_be_bytes());
    p[4..8].copy_from_slice(&90000u32.to_be_bytes());
    p[20..24].copy_from_slice(&id.to_le_bytes());
    p[24] = [5, 1, 3][i as usize];
    p[25] = 0x80;
    p[28..32].copy_from_slice(&((3u32 << 22) | (u32::from(i) << 12)).to_le_bytes());
    p[32..].fill(0xa0 + i as u8);
    if i == 0 {
        p[32..40].copy_from_slice(&[1, 0, 0, 2, 12, 0, critical, 0]);
    }
    p
}
#[test]
fn reordered_packets_wrap_and_publish_exactly_once() {
    let mut v = Video::new(Some(Framing::Records), 256, false).unwrap();
    let mut frames = vec![];
    let mut starts = vec![];
    for id in [u32::MAX, 0] {
        for i in [2, 2, 0, 1, 0] {
            v.push(
                &datagram(id, i, 2),
                100,
                None,
                |a, b| starts.push((a, b)),
                |f| frames.push(f),
            );
        }
    }
    assert_eq!(starts, [(u32::MAX, 90000), (0, 90000)]);
    assert_eq!(frames.len(), 2);
    for f in frames {
        assert_eq!(f.data.len(), 232 + 240 + 12);
        assert!(f.packets.iter().all(|p| p.flags == RECORD_START));
        assert!(f.valid_map());
    }
}
#[test]
fn only_record_detail_may_be_lost() {
    for (mode, critical, expected) in [
        (Framing::Records, 1, 1),
        (Framing::Records, 2, 0),
        (Framing::LengthPrefixed, 1, 0),
        (Framing::Complete, 1, 0),
    ] {
        let mut v = Video::new(Some(mode), 256, false).unwrap();
        let mut frames = Vec::<Frame>::new();
        for i in [0, 2] {
            v.push(
                &datagram(5, i, critical),
                10,
                None,
                |_, _| {},
                |f| frames.push(f),
            );
        }
        v.push(&[], 250, None, |_, _| {}, |_| panic!("premature expiry"));
        v.push(&[], 101000, None, |_, _| {}, |f| frames.push(f));
        assert_eq!(frames.len(), expected);
        if let Some(f) = frames.first() {
            assert_eq!(f.packets[1].flags, LOST);
            assert_eq!(&f.data[232..472], &[0; 240]);
            assert!(f.valid_map());
        }
    }
}
#[test]
fn tail_deadline_has_a_reorder_floor_and_bounds() {
    let mut v = Video::new(Some(Framing::Records), 256, false).unwrap();
    for i in [0, 1] {
        v.push(&datagram(10, i, 2), 100, Some(101), |_, _| {}, |_| panic!());
    }
    v.push(&[], 1299, None, |_, _| {}, |_| panic!());
    let mut frames = vec![];
    v.push(&[], 1300, None, |_, _| {}, |f| frames.push(f));
    assert_eq!(frames[0].packets[2].flags, LOST);
    assert_eq!(frames[0].packets[2].size, 12);
    for size in 0..40 {
        v.push(
            &datagram(11, 0, 1)[..size],
            2000,
            None,
            |_, _| {},
            |_| panic!(),
        );
    }
}
fn pyrf(i: u16, bytes: [u8; 4]) -> Vec<u8> {
    let mut packet = vec![0; 32 + 64 + 4];
    packet[0] = 0x90;
    let p = &mut packet[32..];
    p[..5].copy_from_slice(b"PYRF\x02");
    p[5] = if i == 2 { 2 } else { 1 };
    p[6] = 16 | [1, 2, 8][i as usize];
    p[10..12].copy_from_slice(&5u16.to_be_bytes());
    for (offset, v) in [
        (8, 64u16),
        (28, 1),
        (32, 2),
        (34, 1),
        (36, 4),
        (40, i),
        (42, 3),
        (50, 4),
    ] {
        p[offset..offset + 2].copy_from_slice(&v.to_be_bytes());
    }
    for (offset, v) in [(12, 7u32), (16, 90000), (20, 7), (24, 8)] {
        p[offset..offset + 4].copy_from_slice(&v.to_be_bytes());
    }
    p[30] = 1;
    p[46..49].copy_from_slice(&[2, 1, i as u8]);
    p[64..].copy_from_slice(&bytes);
    packet
}
#[test]
fn foundation_is_versioned_and_uses_inner_xor_groups() {
    let r = Request::default();
    let (a, body) = r.announce(FOUNDATION).unwrap();
    assert_eq!((a.format, a.framing), (65536, Framing::Foundation));
    assert!(body.contains("x-ml-pyrowave.payloadVersion:3 "));
    assert!(!body.contains("Adaptive"));
    let (full, lines) = r.announce(&FOUNDATION.replace("2047", "571")).unwrap();
    assert!(full.full_range);
    assert!(lines.contains("capabilityFlags:571 "));
    assert!(r.select(&FOUNDATION.replace("2047", "539")).is_err());
    assert!(
        r.select(&FOUNDATION.replace("payloadVersion:3", "payloadVersion:2"))
            .is_err()
    );
    assert!(r.select(&FOUNDATION.replace("2047", "3")).is_err());
    let mut v = Video::new(Some(a.framing), 1024, false).unwrap();
    let mut frames = vec![];
    let mut required = pyrf(0, [0, 1, 2, 3]);
    required[43] = 9;
    v.push(
        &required,
        1,
        None,
        |_, _| panic!("unsupported metadata"),
        |_| panic!(),
    );
    for p in [
        pyrf(2, [4, 4, 4, 4]),
        pyrf(0, [0, 1, 2, 3]),
        pyrf(1, [4, 5, 6, 7]),
    ] {
        v.push(&p, 1, None, |_, _| {}, |f| frames.push(f));
    }
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, [1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(frames[0].rtp, 90000);
}
#[test]
fn controller_slots_are_checked_before_narrowing_and_payloads_are_bounded() {
    for bad in [-32768, -16, -1, 16, 255, 256, 65536] {
        assert!(controller::status(bad, 1).is_none());
        assert!(controller::binding(bad, 123).is_none());
        assert!(controller::microphone(bad, 1, 480, &[0]).is_none());
    }
    assert_eq!(controller::status(15, 7).unwrap()[8..], [15, 7, 0, 0]);
    assert!(controller::status(0, 8).is_none());
    assert!(controller::microphone(0, 1, 480, &[1; 513]).is_none());
    let p = controller::microphone(2, 1, 480, &[1, 2]).unwrap();
    assert_eq!(p, [1, 1, 2, 0, 1, 0, 0, 0, 224, 1, 2, 0, 1, 2]);
    let output = [1, 0, 2, 0, 31, 0, 7, 2, 2, 99, 100, 0];
    assert_eq!(controller::feedback(0x5506, &output), Some(2));
    for n in 0..12 {
        assert_eq!(controller::feedback(0x5506, &output[..n]), None);
    }
}

#[test]
fn haptics_pcm_validates_the_entire_packet_and_borrows_samples() {
    use controller::HapticsPcm;
    let mut data = vec![1, 1, 15, 0, 0x78, 0x56, 0x34, 0x12, 240, 0, 0, 0];
    data.extend([0, 128, 255, 127].repeat(240));
    let packet = HapticsPcm::decode(&data).unwrap();
    assert_eq!(packet.controller, 15);
    assert_eq!(packet.sequence, 0x1234_5678);
    assert!(std::ptr::eq(packet.samples, &data[12..]));
    assert_eq!(controller::feedback(0x5601, &data), Some(15));
    for n in 0..data.len() {
        assert!(HapticsPcm::decode(&data[..n]).is_none());
    }
    for (offset, bad) in [(0, 2), (1, 0), (2, 16), (3, 1), (8, 0), (10, 1), (11, 1)] {
        let mut invalid = data.clone();
        invalid[offset] = bad;
        assert!(HapticsPcm::decode(&invalid).is_none());
    }
    data.extend([0; 4]);
    assert!(HapticsPcm::decode(&data).is_none());
    data[8] = 241;
    assert!(HapticsPcm::decode(&data).is_none());
    data[8] = 1;
    assert_eq!(
        HapticsPcm::decode(&data[..16]).unwrap().samples,
        &[0, 128, 255, 127]
    );
}
