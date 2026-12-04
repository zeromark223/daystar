//! Opus packets from an Ogg Opus file (RFC 7845), without the two header
//! packets. The load test's speakers send these as their voice frames, so a
//! real client joining the room hears actual speech.

use bytes::Bytes;
use std::path::Path;

pub fn read_opus_packets(path: &Path) -> Result<Vec<Bytes>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut partial = Vec::new();
    let mut pos = 0;
    while pos + 27 <= bytes.len() {
        if &bytes[pos..pos + 4] != b"OggS" {
            return Err(format!("{}: not an Ogg file", path.display()));
        }
        let segments = bytes[pos + 26] as usize;
        let table = bytes.get(pos + 27..pos + 27 + segments).ok_or("truncated Ogg page")?;
        let mut body = pos + 27 + segments;
        for &size in table {
            let size = size as usize;
            partial.extend_from_slice(bytes.get(body..body + size).ok_or("truncated Ogg page")?);
            body += size;
            // A lacing value below 255 ends the packet; 255 means it continues.
            if size < 255 {
                packets.push(std::mem::take(&mut partial));
            }
        }
        pos = body;
    }
    let starts = |p: Option<&Vec<u8>>, tag: &[u8]| p.is_some_and(|p| p.starts_with(tag));
    if !starts(packets.first(), b"OpusHead") || !starts(packets.get(1), b"OpusTags") {
        return Err(format!("{}: not an Ogg Opus file", path.display()));
    }
    Ok(packets.into_iter().skip(2).map(Bytes::from).collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_the_voice_samples() {
        for n in 0..3 {
            let path = crate::root().join(format!("tools/voice/speaker-{n}.ogg"));
            let packets = super::read_opus_packets(&path).unwrap();
            assert!(packets.len() > 100, "{n}: {}", packets.len());
            assert!(packets.iter().all(|p| !p.is_empty() && p.len() <= daystar::constants::MAX_VOICE_FRAME_BYTES));
        }
    }
}
