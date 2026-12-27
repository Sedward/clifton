//! Record encoding and decoding as specified in `spec/log-format.md`.

use std::error::Error;
use std::fmt;

use clifton_storage::{Batch, LogRecord, Lsn, ObjectId, Op, Timestamp};

use crate::crc32c::crc32c;

/// Magic bytes: `C F L T` in little-endian u32.
pub const MAGIC: u32 = 0x544C_4643;
/// Log format version.
pub const VERSION: u8 = 1;
/// Maximum class name length in bytes.
pub const CLASS_LEN_MAX: usize = 255;
/// Maximum key length in bytes.
pub const KEY_LEN_MAX: usize = 65_536;
/// Maximum payload length in bytes (16 MiB).
pub const PAYLOAD_LEN_MAX: usize = 16 * 1024 * 1024;

/// Errors that can occur during encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// The class name exceeds [`CLASS_LEN_MAX`].
    ClassTooLong,
    /// The key exceeds [`KEY_LEN_MAX`].
    KeyTooLong,
    /// The encoded payload exceeds [`PAYLOAD_LEN_MAX`].
    PayloadTooLong,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::ClassTooLong => write!(f, "class name exceeds {} bytes", CLASS_LEN_MAX),
            EncodeError::KeyTooLong => write!(f, "key exceeds {} bytes", KEY_LEN_MAX),
            EncodeError::PayloadTooLong => {
                write!(f, "encoded payload exceeds {} bytes", PAYLOAD_LEN_MAX)
            }
        }
    }
}

impl Error for EncodeError {}

/// The result of decoding one record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A valid record was decoded. `len` is the total number of bytes consumed.
    Record {
        /// The decoded log record.
        record: LogRecord,
        /// The epoch value from the encoding.
        epoch: u64,
        /// Total bytes consumed (including the CRC).
        len: usize,
    },
    /// The buffer is a strict prefix of what could be a valid record; more bytes needed.
    Incomplete,
    /// The buffer cannot be a valid record, no matter what follows.
    Invalid,
}

/// Encode a [`LogRecord`] and append it to `out`.
///
/// Returns an error if any field exceeds its size limit.
pub fn encode(record: &LogRecord, epoch: u64, out: &mut Vec<u8>) -> Result<(), EncodeError> {
    let class = record.object.class.as_bytes();
    let key = &record.object.key;

    if class.len() > CLASS_LEN_MAX {
        return Err(EncodeError::ClassTooLong);
    }
    if key.len() > KEY_LEN_MAX {
        return Err(EncodeError::KeyTooLong);
    }

    let payload = encode_payload(&record.batch);
    if payload.len() > PAYLOAD_LEN_MAX {
        return Err(EncodeError::PayloadTooLong);
    }

    // Compute the total length pre-CRC to reserve space.
    let pre_crc_len = 4 // magic
        + 1 // version
        + 1 // flags
        + 2 // class_len
        + class.len()
        + 4 // key_len
        + key.len()
        + 8 // epoch
        + 8 // lsn
        + 4 // payload_len
        + payload.len();
    let start = out.len();
    out.reserve(pre_crc_len + 4); // +4 for crc

    // magic
    out.extend_from_slice(&MAGIC.to_le_bytes());
    // version
    out.push(VERSION);
    // flags
    out.push(0);
    // class_len
    out.extend_from_slice(&(class.len() as u16).to_le_bytes());
    // class
    out.extend_from_slice(class);
    // key_len
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    // key
    out.extend_from_slice(key);
    // epoch
    out.extend_from_slice(&epoch.to_le_bytes());
    // lsn
    out.extend_from_slice(&record.lsn.0.to_le_bytes());
    // payload_len
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    // payload
    out.extend_from_slice(&payload);

    // CRC over everything written so far
    let crc = crc32c(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());

    // Check our length math
    debug_assert_eq!(out.len() - start, pre_crc_len + 4);

    Ok(())
}

/// Encode a batch's ops into the payload format.
fn encode_payload(batch: &Batch) -> Vec<u8> {
    let mut buf = Vec::new();
    for op in &batch.ops {
        encode_op(op, &mut buf);
    }
    buf
}

fn encode_op(op: &Op, buf: &mut Vec<u8>) {
    match op {
        Op::Put { key, value } => {
            buf.push(1);
            buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
            buf.extend_from_slice(key);
            buf.extend_from_slice(&(value.len() as u32).to_le_bytes());
            buf.extend_from_slice(value);
        }
        Op::Delete { key } => {
            buf.push(2);
            buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
            buf.extend_from_slice(key);
        }
        Op::DeleteRange { start, end } => {
            buf.push(3);
            buf.extend_from_slice(&(start.len() as u32).to_le_bytes());
            buf.extend_from_slice(start);
            buf.extend_from_slice(&(end.len() as u32).to_le_bytes());
            buf.extend_from_slice(end);
        }
        Op::SetAlarm(ts) => {
            buf.push(4);
            buf.extend_from_slice(&ts.0.to_le_bytes());
        }
        Op::DeleteAlarm => {
            buf.push(5);
        }
    }
}

/// Decode one record from the start of `buf`. Never panics.
pub fn decode(buf: &[u8]) -> Decoded {
    // Need at least magic(4) + version(1) + flags(1) + class_len(2) = 8 bytes.
    if buf.len() < 8 {
        return Decoded::Incomplete;
    }

    // ----- magic -----
    let magic = u32::from_le_bytes(match buf[0..4].try_into() {
        Ok(a) => a,
        Err(_) => return Decoded::Incomplete, // unreachable, we checked len >= 8
    });
    if magic != MAGIC {
        return Decoded::Invalid;
    }

    // ----- version -----
    let version = buf[4];
    if version != VERSION {
        return Decoded::Invalid;
    }

    // ----- flags -----
    let flags = buf[5];
    if flags != 0 {
        return Decoded::Invalid;
    }

    // ----- class_len -----
    let class_len = u16::from_le_bytes(match buf[6..8].try_into() {
        Ok(a) => a,
        Err(_) => return Decoded::Incomplete,
    }) as usize;
    if class_len > CLASS_LEN_MAX {
        return Decoded::Invalid;
    }

    // ----- class -----
    let class_off = 8;
    if buf.len() < class_off + class_len {
        return Decoded::Incomplete;
    }
    let class = match std::str::from_utf8(&buf[class_off..class_off + class_len]) {
        Ok(s) => s.to_string(),
        Err(_) => return Decoded::Invalid,
    };

    // ----- key_len -----
    let key_len_off = class_off + class_len;
    if buf.len() < key_len_off + 4 {
        return Decoded::Incomplete;
    }
    let key_len = u32::from_le_bytes(match buf[key_len_off..key_len_off + 4].try_into() {
        Ok(a) => a,
        Err(_) => return Decoded::Incomplete,
    }) as usize;
    if key_len > KEY_LEN_MAX {
        return Decoded::Invalid;
    }

    // ----- key -----
    let key_off = key_len_off + 4;
    if buf.len() < key_off + key_len {
        return Decoded::Incomplete;
    }
    let key = buf[key_off..key_off + key_len].to_vec();

    // ----- epoch + lsn + payload_len -----
    let fixed_off = key_off + key_len;
    // epoch(8) + lsn(8) + payload_len(4) = 20 bytes
    if buf.len() < fixed_off + 20 {
        return Decoded::Incomplete;
    }

    let epoch = u64::from_le_bytes(match buf[fixed_off..fixed_off + 8].try_into() {
        Ok(a) => a,
        Err(_) => return Decoded::Incomplete,
    });

    let lsn_raw = u64::from_le_bytes(match buf[fixed_off + 8..fixed_off + 16].try_into() {
        Ok(a) => a,
        Err(_) => return Decoded::Incomplete,
    });
    if lsn_raw == 0 {
        return Decoded::Invalid;
    }

    let payload_len = u32::from_le_bytes(match buf[fixed_off + 16..fixed_off + 20].try_into() {
        Ok(a) => a,
        Err(_) => return Decoded::Incomplete,
    }) as usize;
    if payload_len > PAYLOAD_LEN_MAX {
        return Decoded::Invalid;
    }

    // ----- payload -----
    let payload_off = fixed_off + 20;
    let total_len = payload_off + payload_len + 4; // +4 for crc
    if buf.len() < total_len {
        return Decoded::Incomplete;
    }

    // ----- crc -----
    let crc_off = total_len - 4;
    let expected_crc = crc32c(&buf[..crc_off]);
    let stored_crc = u32::from_le_bytes(match buf[crc_off..crc_off + 4].try_into() {
        Ok(a) => a,
        Err(_) => return Decoded::Incomplete,
    });
    if expected_crc != stored_crc {
        return Decoded::Invalid;
    }

    // ----- decode payload -----
    let payload = &buf[payload_off..payload_off + payload_len];
    let batch = match decode_payload(payload) {
        Ok(b) => b,
        Err(()) => return Decoded::Invalid,
    };

    Decoded::Record {
        record: LogRecord {
            object: ObjectId::new(class, key),
            lsn: Lsn(lsn_raw),
            batch,
        },
        epoch,
        len: total_len,
    }
}

/// Decode a payload into a [`Batch`]. Returns `Err(())` on any parse failure.
fn decode_payload(data: &[u8]) -> Result<Batch, ()> {
    let mut ops = Vec::new();
    let mut pos: usize = 0;
    while pos < data.len() {
        let tag = data[pos];
        pos += 1;
        match tag {
            1 => {
                // Put
                if pos + 4 > data.len() {
                    return Err(());
                }
                let key_len =
                    u32::from_le_bytes(data[pos..pos + 4].try_into().map_err(|_| ())?) as usize;
                pos += 4;
                if pos + key_len > data.len() {
                    return Err(());
                }
                let key = data[pos..pos + key_len].to_vec();
                pos += key_len;
                if pos + 4 > data.len() {
                    return Err(());
                }
                let value_len =
                    u32::from_le_bytes(data[pos..pos + 4].try_into().map_err(|_| ())?) as usize;
                pos += 4;
                if pos + value_len > data.len() {
                    return Err(());
                }
                let value = data[pos..pos + value_len].to_vec();
                pos += value_len;
                ops.push(Op::Put { key, value });
            }
            2 => {
                // Delete
                if pos + 4 > data.len() {
                    return Err(());
                }
                let key_len =
                    u32::from_le_bytes(data[pos..pos + 4].try_into().map_err(|_| ())?) as usize;
                pos += 4;
                if pos + key_len > data.len() {
                    return Err(());
                }
                let key = data[pos..pos + key_len].to_vec();
                pos += key_len;
                ops.push(Op::Delete { key });
            }
            3 => {
                // DeleteRange
                if pos + 4 > data.len() {
                    return Err(());
                }
                let start_len =
                    u32::from_le_bytes(data[pos..pos + 4].try_into().map_err(|_| ())?) as usize;
                pos += 4;
                if pos + start_len > data.len() {
                    return Err(());
                }
                let start = data[pos..pos + start_len].to_vec();
                pos += start_len;
                if pos + 4 > data.len() {
                    return Err(());
                }
                let end_len =
                    u32::from_le_bytes(data[pos..pos + 4].try_into().map_err(|_| ())?) as usize;
                pos += 4;
                if pos + end_len > data.len() {
                    return Err(());
                }
                let end = data[pos..pos + end_len].to_vec();
                pos += end_len;
                ops.push(Op::DeleteRange { start, end });
            }
            4 => {
                // SetAlarm
                if pos + 8 > data.len() {
                    return Err(());
                }
                let ts = u64::from_le_bytes(data[pos..pos + 8].try_into().map_err(|_| ())?);
                pos += 8;
                ops.push(Op::SetAlarm(Timestamp(ts)));
            }
            5 => {
                // DeleteAlarm — no fields
                ops.push(Op::DeleteAlarm);
            }
            _ => return Err(()),
        }
    }
    Ok(Batch { ops })
}

/// Scan `buf` starting at `from` for the next valid record.
///
/// Returns the smallest offset `off >= from` such that [`decode(&buf[off..])`](decode) returns
/// [`Decoded::Record`], or `None` if no valid record is found.
pub fn find_next_valid(buf: &[u8], from: usize) -> Option<usize> {
    if from >= buf.len() {
        return None;
    }
    // The magic bytes in little-endian order: 'C' 'F' 'L' 'T'
    const MAGIC_BYTES: [u8; 4] = [0x43, 0x46, 0x4C, 0x54];
    let mut off = from;
    while off + 4 <= buf.len() {
        if buf[off..off + 4] == MAGIC_BYTES {
            if let Decoded::Record { .. } = decode(&buf[off..]) {
                return Some(off);
            }
        }
        off += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // ---- helpers ----

    /// Arbitrary strategy for a valid Lsn (>= 1).
    fn arb_lsn() -> impl Strategy<Value = Lsn> {
        (1u64..).prop_map(Lsn)
    }

    /// Shrinkable strategy for a short Vec<u8> (for keys/values).
    fn arb_short_bytes() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(any::<u8>(), 0..16)
    }

    /// Strategy for a valid UTF-8 class name (length ≤ CLASS_LEN_MAX).
    fn arb_class() -> impl Strategy<Value = String> {
        // Generate short strings that are valid UTF-8.
        any::<String>().prop_filter("class too long", |s| s.len() <= CLASS_LEN_MAX)
    }

    /// Strategy for an arbitrary Op.
    fn arb_op() -> impl Strategy<Value = Op> {
        let leaf_put =
            (arb_short_bytes(), arb_short_bytes()).prop_map(|(k, v)| Op::Put { key: k, value: v });
        let leaf_delete = arb_short_bytes().prop_map(|k| Op::Delete { key: k });
        let leaf_delete_range = (arb_short_bytes(), arb_short_bytes())
            .prop_map(|(s, e)| Op::DeleteRange { start: s, end: e });
        let leaf_set_alarm = any::<u64>().prop_map(|ts| Op::SetAlarm(Timestamp(ts)));
        let leaf_delete_alarm = Just(Op::DeleteAlarm);
        prop_oneof![
            4 => leaf_put,
            2 => leaf_delete,
            1 => leaf_delete_range,
            1 => leaf_set_alarm,
            1 => leaf_delete_alarm,
        ]
    }

    /// Strategy for a valid Batch.
    fn arb_batch() -> impl Strategy<Value = Batch> {
        prop::collection::vec(arb_op(), 0..8).prop_map(|ops| Batch { ops })
    }

    /// Strategy for a valid LogRecord.
    fn arb_log_record() -> impl Strategy<Value = LogRecord> {
        (arb_class(), arb_short_bytes(), arb_lsn(), arb_batch()).prop_map(
            |(class, key, lsn, batch)| LogRecord {
                object: ObjectId::new(class, key),
                lsn,
                batch,
            },
        )
    }

    /// Strategy for an arbitrary epoch.
    fn arb_epoch() -> impl Strategy<Value = u64> {
        any::<u64>()
    }

    // ---- prop_roundtrip ----

    proptest! {
        #[test]
        fn prop_roundtrip(record in arb_log_record(), epoch in arb_epoch()) {
            let mut buf = Vec::new();
            encode(&record, epoch, &mut buf).unwrap();
            match decode(&buf) {
                Decoded::Record { record: decoded, epoch: decoded_epoch, len } => {
                    assert_eq!(decoded, record);
                    assert_eq!(decoded_epoch, epoch);
                    assert_eq!(len, buf.len());
                }
                other => panic!("expected Record, got {:?}", other),
            }
        }

        #[test]
        fn prop_two_record_concat(
            r1 in arb_log_record(), e1 in arb_epoch(),
            r2 in arb_log_record(), e2 in arb_epoch(),
        ) {
            let mut buf = Vec::new();
            encode(&r1, e1, &mut buf).unwrap();
            let len1 = buf.len();
            encode(&r2, e2, &mut buf).unwrap();

            match decode(&buf) {
                Decoded::Record { record, epoch, len } => {
                    assert_eq!(record, r1);
                    assert_eq!(epoch, e1);
                    assert_eq!(len, len1);
                }
                other => panic!("expected Record for first, got {:?}", other),
            }
        }
    }

    // ---- prop_any_strict_prefix_is_incomplete ----

    proptest! {
        #[test]
        fn prop_any_strict_prefix_is_incomplete(
            record in arb_log_record(),
            epoch in arb_epoch(),
        ) {
            let mut buf = Vec::new();
            encode(&record, epoch, &mut buf).unwrap();
            // Every strict prefix must be Incomplete (never Invalid).
            for i in 0..buf.len() {
                let prefix = &buf[..i];
                // Must be Incomplete; it is never Invalid because the original
                // is a valid record and every prefix is consistent with it so far.
                assert_eq!(decode(prefix), Decoded::Incomplete,
                    "prefix of length {} of a valid record should be Incomplete, got {:?}",
                    i, decode(prefix));
            }
        }
    }

    // ---- prop_any_single_bit_flip_is_detected ----

    proptest! {
        #[test]
        fn prop_any_single_bit_flip_is_detected(
            record in arb_log_record(),
            epoch in arb_epoch(),
            byte_idx in any::<usize>(),
            bit_idx in 0usize..8,
        ) {
            let mut buf = Vec::new();
            encode(&record, epoch, &mut buf).unwrap();

            // Every bit of the record is a candidate (the index is taken modulo the length, so no
            // case is skipped). CRC32C detects every single-bit error, so the result must never
            // be a record: Invalid, or Incomplete if the flip enlarged a length field (A3).
            let byte_idx = byte_idx % buf.len();
            let mut flipped = buf.clone();
            flipped[byte_idx] ^= 1u8 << bit_idx;
            let _ = (&record, epoch);
            prop_assert!(
                !matches!(decode(&flipped), Decoded::Record { .. }),
                "flip of bit {} in byte {} went undetected", bit_idx, byte_idx
            );
        }
    }

    // ---- prop_random_bytes_never_panic ----

    proptest! {
        #[test]
        fn prop_random_bytes_never_panic_decode(data in prop::collection::vec(any::<u8>(), 0..1024)) {
            let _ = decode(&data);
        }

        #[test]
        fn prop_random_bytes_never_panic_find(data in prop::collection::vec(any::<u8>(), 0..1024), from in any::<usize>()) {
            let _ = find_next_valid(&data, from);
        }
    }

    // ---- crc check value (already in crc32c tests, but here for integration) ----
    // tested in crc32c module

    // ---- encode limit errors ----

    #[test]
    fn encode_class_too_long() {
        let record = LogRecord {
            object: ObjectId::new("x".repeat(CLASS_LEN_MAX + 1), b"k".to_vec()),
            lsn: Lsn(1),
            batch: Batch::default(),
        };
        let mut buf = Vec::new();
        assert_eq!(encode(&record, 0, &mut buf), Err(EncodeError::ClassTooLong));
    }

    #[test]
    fn encode_key_too_long() {
        let record = LogRecord {
            object: ObjectId::new("c", vec![0u8; KEY_LEN_MAX + 1]),
            lsn: Lsn(1),
            batch: Batch::default(),
        };
        let mut buf = Vec::new();
        assert_eq!(encode(&record, 0, &mut buf), Err(EncodeError::KeyTooLong));
    }

    #[test]
    fn encode_payload_too_long() {
        // Build a batch whose encoded payload is just over the limit.
        // A Put with 16 MiB of value: tag(1) + key_len(4) + key(0) + value_len(4) + value(16MiB)
        // = 9 + 16 MiB > 16 MiB.
        let record = LogRecord {
            object: ObjectId::new("c", b"k".to_vec()),
            lsn: Lsn(1),
            batch: Batch {
                ops: vec![Op::Put {
                    key: Vec::new(),
                    value: vec![0u8; PAYLOAD_LEN_MAX],
                }],
            },
        };
        let mut buf = Vec::new();
        assert_eq!(
            encode(&record, 0, &mut buf),
            Err(EncodeError::PayloadTooLong)
        );
    }

    // ---- find_next_valid ----

    #[test]
    fn find_next_valid_after_garbage() {
        let mut buf = vec![0x00u8; 10]; // garbage
        let record = LogRecord {
            object: ObjectId::new("c", b"k".to_vec()),
            lsn: Lsn(1),
            batch: Batch {
                ops: vec![Op::DeleteAlarm],
            },
        };
        encode(&record, 0, &mut buf).unwrap();

        // Scan from 0: the first 10 bytes are garbage (no magic), so it should
        // find the record at offset 10.
        let found = find_next_valid(&buf, 0);
        assert_eq!(found, Some(10));

        // Scan from 10 should find it at 10.
        let found = find_next_valid(&buf, 10);
        assert_eq!(found, Some(10));

        // Scan from 11 should return None (only garbage after).
        let found = find_next_valid(&buf, 11);
        assert_eq!(found, None);
    }

    #[test]
    fn find_next_valid_none_on_empty() {
        assert_eq!(find_next_valid(&[], 0), None);
        assert_eq!(find_next_valid(&[], 10), None);
    }

    #[test]
    fn find_next_valid_none_when_from_past_end() {
        let buf = vec![0u8; 8];
        assert_eq!(find_next_valid(&buf, 100), None);
    }
}
