//! Provider-owned transports can feed a selected sink directly. The pipe owns
//! framing and lifetime only. No GameStream session or decoder participates.
use super::*;
use std::io::{self, BufRead, Read, Write};

#[derive(serde::Deserialize)]
struct Descriptor {
    encoding: String,
    #[serde(default)]
    channels: u32,
    #[serde(default)]
    rate: u32,
    #[serde(default)]
    speaker_mask: u64,
    #[serde(default)]
    frame_bytes: usize,
}

pub(crate) fn transfer(target: &str) -> Result<()> {
    let mut prefs = crate::plugins::preferences();
    match target {
        "audio-output" => run(Factory::<Audio>::select(&mut prefs)?, true),
        "data-output" => run(Factory::<Data>::select(&mut prefs)?, false),
        _ => Err("expected audio-output or data-output".into()),
    }
}

fn run<T>(factory: Option<Factory<T>>, audio: bool) -> Result<()> {
    let factory = factory.ok_or("no package provider selected for this stream")?;
    let submit = factory
        .module()
        .extensions
        .extra
        .submit
        .ok_or("provider requires M7_DATA_VIEW")?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    // Bound descriptor storage separately from the data flowing through it.
    let mut header = Vec::new();
    input.by_ref().take(65537).read_until(b'\n', &mut header)?;
    if header.pop() != Some(b'\n') {
        return Err("missing or oversized stream descriptor".into());
    }
    let d: Descriptor = serde_json::from_slice(&header)?;
    if d.encoding.is_empty()
        || !d.encoding.bytes().all(|c| c.is_ascii_graphic())
        || (d.speaker_mask != 0 && d.speaker_mask.count_ones() != d.channels)
        || (audio && (d.channels == 0 || d.rate == 0 || d.frame_bytes == 0))
    {
        return Err("invalid stream descriptor".into());
    }
    let format = Format {
        channels: d.channels,
        rate: d.rate,
        speaker_mask: d.speaker_mask,
    };
    let encoding = CString::new(d.encoding)?;
    let sink = factory.open(Open {
        channels: d.channels,
        rate: d.rate,
        ..Open::default()
    })?;
    let send = |event, bytes: &[u8], record_bytes, offset| -> Result<()> {
        let mut view = data_view(bytes, &encoding, format, d.frame_bytes);
        view.event = event;
        view.descriptor = header.as_ptr();
        view.descriptor_bytes = header.len();
        view.record_bytes = record_bytes;
        view.offset = offset;
        // SAFETY: instance, header, encoding and chunk outlive this call.
        // The provider can reject a format before the producer sends data.
        if unsafe { submit(sink.raw().as_ptr(), &view) } != 0 {
            return Err("provider declined stream data".into());
        }
        Ok(())
    };
    send(1, &[], 0, 0)?;
    writeln!(output, "{{\"ready\":true}}")?;
    output.flush()?;
    copy_records(&mut input, d.frame_bytes, |chunk, total, offset| {
        send(0, chunk, total, offset)
    })?;
    send(2, &[], 0, 0)?;
    drop(sink);
    writeln!(output, "{{\"complete\":true}}")?;
    Ok(())
}

fn copy_records(
    input: &mut impl Read,
    stride: usize,
    mut submit: impl FnMut(&[u8], u64, u64) -> Result<()>,
) -> Result<()> {
    let mut buffer = [0; 64 * 1024];
    // Preserve complete frames when they fit. Very large frames can still
    // travel as fragments with an explicit offset and logical record size.
    let window = if (1..=buffer.len()).contains(&stride) {
        buffer.len() / stride * stride
    } else {
        buffer.len()
    };
    loop {
        let mut length = [0; 8];
        input.read_exact(&mut length)?;
        let total = u64::from_be_bytes(length);
        if total == 0 {
            return Ok(());
        }
        if stride != 0 && !total.is_multiple_of(stride as u64) {
            return Err("record contains an incomplete frame".into());
        }
        let mut offset = 0;
        while offset < total {
            let n = (total - offset).min(window as u64) as usize;
            let chunk = &mut buffer[..n];
            input.read_exact(chunk)?;
            submit(chunk, total, offset)?;
            offset += n as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_records_use_the_same_buffer_and_require_a_terminator() {
        let mut data = u64::MAX.to_be_bytes().to_vec();
        data.resize(8 + 2 * 65536, 1);
        let mut seen = vec![];
        let result = copy_records(&mut data.as_slice(), 0, |chunk, total, offset| {
            assert_eq!(total, u64::MAX);
            seen.push((offset, chunk.len()));
            Ok(())
        });
        assert_eq!(seen, [(0, 65536), (65536, 65536)]);
        assert!(result.is_err());
    }
}
