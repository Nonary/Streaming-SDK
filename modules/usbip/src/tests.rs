use super::*;
use std::io::Cursor;
#[derive(Default)]
struct Wire {
    incoming: Cursor<Vec<u8>>,
    outgoing: Vec<u8>,
}
impl Read for Wire {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = b.len().min(3);
        self.incoming.read(&mut b[..n])
    }
}
impl Write for Wire {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.outgoing.extend(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct Echo;
impl Device for Echo {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            path: "/usb/2-1".into(),
            bus_id: "2-1".into(),
            bus: 2,
            number: 7,
            speed: 2,
            vendor: 1,
            product: 2,
            revision: 1,
            class: [0; 3],
            configuration: 1,
            configurations: 1,
            interfaces: vec![[3, 0, 0]],
        }
    }
    fn transfer(&mut self, t: Transfer<'_>, data: &mut [u8]) -> Result<usize, i32> {
        assert!(t.input);
        data[..2].copy_from_slice(&[17, 18]);
        Ok(2)
    }
}
fn import_wire() -> Wire {
    let mut w = Wire::default();
    w.incoming
        .get_mut()
        .extend([1, 17, 128, 3, 0, 0, 0, 0, b'2', b'-', b'1']);
    w.incoming.get_mut().resize(40, 0);
    w
}
fn submit() -> [u8; 48] {
    let mut h = [0; 48];
    h[..20].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 5, 0, 2, 0, 7, 0, 0, 0, 1, 0, 0, 0, 1]);
    h[27] = 64;
    h
}
#[test]
fn fragmented_import_short_read_then_unlink_retains_request_ids() {
    let mut w = import_wire();
    w.incoming.get_mut().extend(submit());
    let mut unlink = submit();
    unlink[3] = 2;
    unlink[7] = 6;
    unlink[23] = 5;
    unlink[27] = 0;
    w.incoming.get_mut().extend(unlink);
    assert_eq!(serve(&mut w, &mut Echo, false).unwrap(), Request::Import);
    assert_eq!(&w.outgoing[..8], &[1, 17, 0, 3, 0, 0, 0, 0]);
    assert_eq!(w.outgoing.len(), 320 + 48 + 2 + 48);
    let r = &w.outgoing[320..];
    assert_eq!(&r[..8], &[0, 0, 0, 3, 0, 0, 0, 5]);
    assert_eq!(word(r, 24), 2);
    assert_eq!(&r[48..58], &[17, 18, 0, 0, 0, 4, 0, 0, 0, 6]);
}
#[test]
fn server_rejects_invalid_and_excessive_isochronous_requests_before_dispatch() {
    for (offset, value) in [(8, 3), (12, 2), (16, 16), (24, 65537), (32, 4097)] {
        let mut w = import_wire();
        let mut h = submit();
        put(&mut h, offset, value);
        w.incoming.get_mut().extend(h);
        assert_eq!(
            serve(&mut w, &mut Echo, false).unwrap_err().kind(),
            InvalidData
        );
    }
}
#[test]
fn importer_rejects_wrong_sequence_wrong_device_and_excess_length() {
    for (offset, value) in [(4, 3), (8, 1), (24, 65), (32, 1)] {
        let mut w = Wire::default();
        let mut h = [0; 48];
        h[3] = 3;
        h[7] = 1;
        put(&mut h, offset, value);
        w.incoming.get_mut().extend(h);
        let mut c = Client {
            stream: w,
            device: Echo.info(),
            sequence: 0,
        };
        assert_eq!(
            c.submit(Transfer {
                input: true,
                endpoint: 1,
                length: 64,
                data: &[],
                setup: [0; 8],
                interval: 1
            })
            .unwrap_err()
            .kind(),
            InvalidData
        );
    }
}
#[test]
fn bounded_device_list_and_invalid_local_request() {
    let mut w = Wire::default();
    w.incoming
        .get_mut()
        .extend([1, 17, 0, 5, 0, 0, 0, 0, 0, 0, 1, 0]);
    assert_eq!(list(w).unwrap_err().kind(), InvalidData);
    let mut c = Client {
        stream: Wire::default(),
        device: Echo.info(),
        sequence: 0,
    };
    assert!(
        c.submit(Transfer {
            input: false,
            endpoint: 2,
            length: 64,
            data: &[0],
            setup: [0; 8],
            interval: 1
        })
        .is_err()
    );
    assert!(c.stream.outgoing.is_empty());
}

#[test]
fn fragmented_iso_in_compacts_short_packets_and_propagates_frame() {
    let mut w = import_wire();
    let mut h = submit();
    put(&mut h, 28, 77);
    put(&mut h, 32, 2);
    w.incoming.get_mut().extend(h);
    w.incoming
        .get_mut()
        .extend(iso::descriptors(&[16, 48], 64).unwrap());
    assert_eq!(serve(&mut w, &mut Echo, false).unwrap(), Request::Import);
    let response = &w.outgoing[320..];
    assert_eq!(word(response, 28), 77);
    assert_eq!(word(response, 32), 2);
    assert_eq!(&response[48..52], &[17, 18, 17, 18]);
    // Independently decode each completion and reject a mismatched schedule.
    for corrupt in [false, true] {
        let mut response = response.to_vec();
        if corrupt {
            put(&mut response, 68, 15);
        }
        let mut c = Client {
            stream: Wire {
                incoming: Cursor::new(response),
                ..Wire::default()
            },
            device: Echo.info(),
            sequence: 4,
        };
        let result = c.submit_iso(
            Transfer {
                input: true,
                endpoint: 1,
                setup: [0; 8],
                length: 64,
                data: &[],
                interval: 1,
            },
            77,
            &[16, 48],
        );
        if corrupt {
            assert_eq!(result.unwrap_err().kind(), InvalidData);
        } else {
            let (completion, packets) = result.unwrap();
            assert_eq!(completion.data, [17, 18, 17, 18]);
            assert_eq!(packets, [(2, 0), (2, 0)]);
        }
    }
}

#[test]
fn malformed_iso_schedule_never_dispatches_even_the_first_packet() {
    struct Unreachable;
    impl Device for Unreachable {
        fn info(&self) -> DeviceInfo {
            Echo.info()
        }
        fn transfer(&mut self, _: Transfer<'_>, _: &mut [u8]) -> Result<usize, i32> {
            panic!("bad schedule reached device")
        }
    }
    for (offset, value) in [
        (16, 15),
        (16, u32::MAX),
        (20, 0),
        (20, 49),
        (24, 1),
        (28, 1),
    ] {
        let mut w = import_wire();
        let mut h = submit();
        put(&mut h, 32, 2);
        w.incoming.get_mut().extend(h);
        let mut desc = iso::descriptors(&[16, 48], 64).unwrap();
        put(&mut desc, offset, value);
        w.incoming.get_mut().extend(desc);
        assert_eq!(
            serve(&mut w, &mut Unreachable, false).unwrap_err().kind(),
            InvalidData
        );
    }
    for lengths in [&[1, 3][..], &[0, 8], &[3, u32::MAX], &[9]] {
        assert_eq!(
            iso::descriptors(lengths, 8).unwrap_err().kind(),
            InvalidData
        );
    }
}
