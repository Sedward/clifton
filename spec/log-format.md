# Log format, version 1

The on-disk format of `clifton-log-file` (ARCHITECTURE.md §7.2, M2 design S5–S6). Changing it
needs a new version number. All integers are **little-endian**.

## Files

The log lives in one directory (for example `log/`). It is a sequence of **segment** files named
by the global sequence number of their first record, zero-padded to 20 digits so that bytewise
order is numeric order:

```
log/00000000000000000001.seg
log/00000000000000000137.seg
```

A segment is a concatenation of records with no header. The **global sequence number** counts
records across all objects and segments, starting at 1; it is not stored (it is the record's
position) and only names segments.

## Record

| Field | Type | Notes |
|-------|------|-------|
| magic | u32 | `0x544C_4643` (the bytes `C F L T`) |
| version | u8 | `1` |
| flags | u8 | `0`; any other value is invalid in version 1 |
| class_len | u16 | |
| class | bytes | UTF-8 |
| key_len | u32 | |
| key | bytes | |
| epoch | u64 | `0` until M7 |
| lsn | u64 | `≥ 1` |
| payload_len | u32 | length of the payload in bytes |
| payload | bytes | the batch's ops, below |
| crc | u32 | CRC32C (Castagnoli) of every byte of the record before this field |

Limits: `class_len ≤ 255`, `key_len ≤ 65 536`, `payload_len ≤ 16 MiB`. A larger declared length
makes the record invalid (it protects recovery from allocating gigabytes on a corrupt length).

### Payload

A sequence of ops until `payload_len` bytes are used (an empty payload is an empty batch):

| Op | Tag u8 | Fields |
|----|--------|--------|
| Put | 1 | key_len u32, key, value_len u32, value |
| Delete | 2 | key_len u32, key |
| DeleteRange | 3 | start_len u32, start, end_len u32, end |
| SetAlarm | 4 | timestamp u64 (ms) |
| DeleteAlarm | 5 | — |

An unknown tag, or a field that runs past the payload, makes the record invalid.

## Reading

A record is **valid** when its magic, version, flags and lengths are in range, it fits in the
remaining bytes, its CRC matches, and its payload decodes. Recovery reads the segments in order
(M2 design S5):

- clean end of the last segment: done;
- an invalid record in the **last** segment with **no valid record after it** (scanning forward
  byte by byte for one is allowed, and required): a torn tail. Truncate there and sync;
- an invalid record anywhere else, or one followed by a valid record: `Corrupt`;
- per object, LSNs must go 1, 2, 3, ... across the whole log (after truncation of old segments:
  consecutive from the first one present), or `Corrupt`.

Known limitation (A3, M2 Q2): a bit flip in the final record of the log is indistinguishable from
a torn tail and loses that record silently.

## CRC32C

Polynomial `0x1EDC6F41` (reflected `0x82F63B78`), initial value `0xFFFFFFFF`, final XOR
`0xFFFFFFFF`. Check value: `crc32c(b"123456789") == 0xE3069283`.
