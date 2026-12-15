//! v1 LZ4 frames have no cross-frame dictionary. Reuse eight output slots
//! across batches and feed the consumer in file order, regardless of scheduling.
use super::*;

pub(super) struct Slot {
    bytes: Vec<u8>,
    scratch: Vec<u8>,
    stored: usize,
}

fn buffer(size: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "CUBT block allocation failed"))?;
    bytes.resize(size, 0);
    Ok(bytes)
}

fn prepare(slots: &mut Vec<Slot>, count: usize, scratch_size: usize) -> io::Result<&mut [Slot]> {
    while slots.len() < count {
        slots.push(Slot {
            bytes: buffer(BODY_CHUNK)?,
            scratch: buffer(scratch_size)?,
            stored: 0,
        });
    }
    Ok(&mut slots[..count])
}

pub(super) fn encode_batch(
    slots: &mut Vec<Slot>,
    batch: &[u8],
    writer: &mut BodyWriter<'_>,
) -> io::Result<()> {
    let chunks: Vec<_> = batch.chunks(BODY_CHUNK).collect();
    let slots = prepare(slots, chunks.len(), lz4::encode_scratch_size())?;
    parallel_for(slots, |i, slot| {
        slot.stored = lz4::encode(&mut slot.bytes, chunks[i], &mut slot.scratch);
        Ok(())
    })?;
    for (raw, slot) in chunks.iter().zip(slots) {
        if slot.stored > 0 && slot.stored < raw.len() {
            writer.write_frame(raw.len(), slot.stored as u32, &slot.bytes[..slot.stored])?;
        } else {
            writer.write_frame(raw.len(), RAW_BLOCK_BIT | raw.len() as u32, raw)?;
        }
    }
    Ok(())
}

struct Frame {
    raw_len: usize,
    stored: std::ops::Range<usize>,
}

pub(super) fn decode(file: &mut File, body: &mut BodyReader) -> io::Result<()> {
    decode_stream(
        file,
        body.header.body_len as usize,
        body.header.payload_len as usize,
        |bytes| body.consume(bytes),
    )
}

fn decode_stream(
    source: &mut impl Read,
    mut remaining: usize,
    payload_len: usize,
    mut consume: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let overhead = remaining.div_ceil(BODY_CHUNK) * 8;
    if payload_len <= overhead || payload_len > remaining + overhead {
        return Err(invalid_data("CUBT payload length is inconsistent"));
    }
    // Read at most one batch ahead. Neither the packed arena nor the eight
    // independent output slots can grow beyond BATCH_BLOCKS * BODY_CHUNK.
    let mut payload = source.take(payload_len as u64);
    let mut packed = buffer(payload_len.min(BATCH_BLOCKS * BODY_CHUNK))?;
    let mut batch = Vec::with_capacity(BATCH_BLOCKS);
    let mut buffers = Vec::new();
    while remaining != 0 {
        batch.clear();
        let mut offset = 0;
        while remaining != 0 && batch.len() < BATCH_BLOCKS {
            let mut header = [0; 8];
            payload.read_exact(&mut header)?;
            let raw_len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            let tag = u32::from_le_bytes(header[4..].try_into().unwrap());
            let stored_len = (tag & BLOCK_LENGTH_MASK) as usize;
            if raw_len != remaining.min(BODY_CHUNK)
                || stored_len == 0
                || stored_len > raw_len
                || (tag & RAW_BLOCK_BIT != 0) != (stored_len == raw_len)
            {
                return Err(invalid_data("CUBT block lengths are inconsistent"));
            }
            let stored = offset..offset + stored_len;
            let bytes = packed
                .get_mut(stored.clone())
                .ok_or_else(|| invalid_data("CUBT block exceeds payload length"))?;
            payload.read_exact(bytes)?;
            batch.push(Frame { raw_len, stored });
            offset += stored_len;
            remaining -= raw_len;
        }
        let slots = prepare(&mut buffers, batch.len(), lz4::decode_scratch_size())?;
        parallel_for(slots, |i, slot| {
            let frame = &batch[i];
            if frame.stored.len() != frame.raw_len
                && lz4::decode(
                    &mut slot.bytes[..frame.raw_len],
                    &packed[frame.stored.clone()],
                    &mut slot.scratch,
                ) != frame.raw_len
            {
                return Err(invalid_data("CUBT LZ4 block is corrupt"));
            }
            Ok(())
        })?;
        for (frame, slot) in batch.iter().zip(slots) {
            consume(if frame.raw_len == frame.stored.len() {
                &packed[frame.stored.clone()]
            } else {
                &slot.bytes[..frame.raw_len]
            })?;
        }
    }
    if payload.limit() != 0 {
        return Err(invalid_data("CUBT payload has trailing data"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_bytes(mut bytes: &[u8], body_len: usize) -> io::Result<()> {
        let payload_len = bytes.len();
        decode_stream(&mut bytes, body_len, payload_len, |_| Ok(()))
    }

    #[test]
    fn frame_parser_rejects_inconsistent_tags_lengths_and_trailing_bytes() {
        let raw = [
            4u32.to_le_bytes(),
            (RAW_BLOCK_BIT | 4).to_le_bytes(),
            *b"data",
        ]
        .concat();
        assert!(decode_bytes(&raw, 4).is_ok());
        assert!(decode_bytes(&raw, 3).is_err());
        assert!(decode_bytes(&raw[..7], 4).is_err());
        assert!(decode_bytes(&raw[..11], 4).is_err());
        let mut invalid = raw.clone();
        invalid[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert!(decode_bytes(&invalid, 4).is_err());
        invalid[4..8].copy_from_slice(&(RAW_BLOCK_BIT | 3).to_le_bytes());
        assert!(decode_bytes(&invalid[..11], 4).is_err());
        let mut trailing = raw;
        trailing.push(0);
        assert!(decode_bytes(&trailing, 4).is_err());
    }

    #[test]
    fn streaming_consumes_each_batch_before_reading_the_next_one() {
        use std::cell::Cell;

        struct Guarded<'a> {
            input: io::Cursor<Vec<u8>>,
            consumed: &'a Cell<usize>,
        }
        impl Read for Guarded<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                assert!(out.len() <= BODY_CHUNK);
                let next = self.input.position() as usize / (BODY_CHUNK + 8);
                assert!(next < self.consumed.get() + BATCH_BLOCKS);
                // Force short reads for payloads as well as bounded requests.
                let take = out.len().min(128 * 1024);
                self.input.read(&mut out[..take])
            }
        }
        let frames = BATCH_BLOCKS * 2 + 1;
        let mut data = Vec::with_capacity(frames * (BODY_CHUNK + 8));
        for n in 0..frames {
            data.extend_from_slice(&(BODY_CHUNK as u32).to_le_bytes());
            data.extend_from_slice(&(RAW_BLOCK_BIT | BODY_CHUNK as u32).to_le_bytes());
            data.resize(data.len() + BODY_CHUNK, n as u8);
        }
        let consumed = Cell::new(0);
        let len = data.len();
        let mut reader = Guarded {
            input: io::Cursor::new(data),
            consumed: &consumed,
        };
        decode_stream(&mut reader, frames * BODY_CHUNK, len, |bytes| {
            assert_eq!(bytes.len(), BODY_CHUNK);
            assert!(bytes.iter().all(|&v| v == consumed.get() as u8));
            consumed.set(consumed.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(consumed.get(), frames);
        assert_eq!(reader.input.position(), len as u64);
    }

    #[test]
    fn malformed_second_batch_and_trailing_data_are_rejected_without_overread() {
        let mut encoded = vec![0; BODY_CHUNK];
        let mut scratch = vec![0; lz4::encode_scratch_size()];
        let len = lz4::encode(&mut encoded, &vec![7; BODY_CHUNK], &mut scratch);
        assert!(len > 0 && len < BODY_CHUNK);
        let mut first = vec![];
        for _ in 0..BATCH_BLOCKS {
            first.extend_from_slice(&(BODY_CHUNK as u32).to_le_bytes());
            first.extend_from_slice(&(len as u32).to_le_bytes());
            first.extend_from_slice(&encoded[..len]);
        }
        let body_len = BATCH_BLOCKS * BODY_CHUNK + 4;
        let raw = [
            4u32.to_le_bytes(),
            (RAW_BLOCK_BIT | 4).to_le_bytes(),
            *b"tail",
        ]
        .concat();
        let mut invalid_tag = raw.clone();
        invalid_tag[4..8].copy_from_slice(&4u32.to_le_bytes());
        let mut trailing = raw.clone();
        trailing.push(1);
        let mut corrupt = raw.clone();
        corrupt[4..8].copy_from_slice(&1u32.to_le_bytes());
        for tail in [
            &raw[..7],
            &raw[..11],
            &invalid_tag,
            &corrupt[..9],
            &trailing,
        ] {
            let mut data = first.clone();
            data.extend_from_slice(tail);
            let payload_len = data.len();
            data.extend_from_slice(b"outside");
            let mut reader = io::Cursor::new(data);
            let mut count = 0;
            assert!(decode_stream(&mut reader, body_len, payload_len, |_| {
                count += 1;
                Ok(())
            })
            .is_err());
            assert!(count >= BATCH_BLOCKS);
            assert!(reader.position() <= payload_len as u64);
        }
    }
}
