//! A self-checking host and receiver. No SDK protocol, codec or player.
use super::{Error, FRAMES, HEIGHT, WIDTH, configure, stream};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// The wire format is an index and a sequence of (length, intensity) runs.
// A zero-length run ends the current frame.
fn encode(index: u8, pixels: &[u8]) -> Vec<u8> {
    let mut packet = vec![index];
    let mut remaining = pixels;
    while let [first, ..] = remaining {
        let run = remaining
            .iter()
            .take(255)
            .take_while(|p| *p == first)
            .count();
        packet.extend([run as u8, *first]);
        remaining = &remaining[run..];
    }
    packet.push(0);
    packet
}

fn receive(socket: TcpStream, gain: u8) -> Result<(), Error> {
    let mut bytes = std::io::BufReader::new(socket).bytes();
    let mut byte = || {
        bytes
            .next()
            .ok_or("unexpected end of stream")
            .and_then(|b| b.map_err(|_| "read failed"))
    };
    for index in 0..FRAMES {
        assert_eq!(byte()?, index);
        let mut position = 0;
        loop {
            let count = byte()? as usize;
            if count == 0 {
                break;
            }
            let color = byte()?;
            for _ in 0..count {
                let block = position % WIDTH / 8;
                let row = position / WIDTH;
                let original = ((13 * block + 7 * row + 3 * index as usize) % 256) as u8;
                assert_eq!(color, original.saturating_add(gain));
                position += 1;
            }
        }
        assert_eq!(position, WIDTH * HEIGHT);
    }
    assert!(bytes.next().is_none());
    Ok(())
}

fn roundtrip(path: &Path, expected: u8, next: Option<u8>) -> Result<(), Error> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let receiver = TcpStream::connect(listener.local_addr()?)?;
    receiver.set_read_timeout(Some(Duration::from_secs(10)))?;
    let (mut sender, _) = listener.accept()?;
    sender.set_write_timeout(Some(Duration::from_secs(10)))?;
    let client = thread::spawn(move || receive(receiver, expected));
    let result = stream(path, |index, pixels| {
        if index == FRAMES / 2 {
            // A second manager edits the next stream while this one is running.
            configure(path, next)?;
        }
        sender.write_all(&encode(index, pixels))?;
        Ok(())
    });
    drop(sender);
    let received = client.join();
    result?;
    received.map_err(|_| "receiver rejected the stream")??;
    println!("verified {FRAMES} frames over TCP with gain {expected}");
    Ok(())
}

pub fn verify() -> Result<(), Error> {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let root = std::env::temp_dir().join(format!("host-example-{}-{nonce}", std::process::id()));
    fs::create_dir(&root)?;
    let db = root.join("plugins.db");
    let result = [(0, Some(9)), (9, Some(21)), (21, None), (0, None)]
        .into_iter()
        .try_for_each(|(gain, next)| roundtrip(&db, gain, next));
    fs::remove_dir_all(&root)?;
    result
}

#[test]
fn independent_host_streams_through_settings_changes() {
    verify().unwrap();
}
