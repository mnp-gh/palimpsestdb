//! The WAL: one record per committed Transaction, appended and fsynced
//! before the Transaction is Applied (ADR 0004).
//!
//! The file is a header followed by records:
//!
//! ```text
//! header := magic (8 bytes) ‖ format version (u32) ‖ trimmed_up_to (u64)
//!           ‖ CRC32C of the header's first 20 bytes (u32)
//! record := body length (u32) ‖ CRC32C of body (u32) ‖ body
//! body   := Commit Timestamp (u64) ‖ write count (u32) ‖ write*
//! write  := key length (u32) ‖ key ‖ 0x00                         (tombstone)
//!         | key length (u32) ‖ key ‖ 0x01 ‖ value length (u32) ‖ value
//! ```
//!
//! Integers are big-endian, like every integer PalimpsestDB encodes itself
//! (BSON, which is stored as is, has its own little-endian format). Keys
//! are logical keys and values are BSON, exactly as in the Write Set.
//!
//! `trimmed_up_to` is the newest commit a Checkpoint cut from the WAL (0 if
//! none): the Storage Engine flushed it and every commit before it, and
//! every record is above it (ADR 0015).
//!
//! All I/O goes through the [`WalFile`] seam, so tests can simulate power
//! loss with `SimDisk`. Every implementation passes `conformance`.
//!
//! The seam is a `Box<dyn WalFile>` rather than a generic parameter, an
//! exception to the generics-at-seams rule in `docs/CONVENTIONS.md`: a
//! generic would spread a second type parameter through `Node` and
//! `Transaction` for a virtual call that costs nothing next to an fsync.
//!
//! `SimDisk` and `conformance` exist only for tests, so they are public
//! only with the `testing` feature: the crash tests in `tests/` can use
//! nothing else, and `psdb-core`'s own dev-dependency turns it on.

#[cfg(any(test, feature = "testing"))]
pub mod conformance;
mod file;
#[cfg(any(test, feature = "testing"))]
mod sim;

pub use file::{OsWalFile, WalFile};
#[cfg(any(test, feature = "testing"))]
pub use sim::{SimDisk, SimWalFile};

use crate::error::{Error, Result};
use crate::transaction::{Write, WriteSet};

const MAGIC: [u8; 8] = *b"PSDBWAL\0";
const FORMAT_VERSION: u32 = 2;
/// Magic, format version, `trimmed_up_to` and their CRC32C.
const HEADER_LEN: usize = MAGIC.len() + 4 + 8 + 4;
/// Length and CRC32C.
const FRAME_LEN: usize = 8;
/// Commit Timestamp and write count.
const MIN_BODY_LEN: usize = 12;
/// Key length and value tag: a deletion of the empty key.
const MIN_WRITE_LEN: usize = 5;

// The WAL's own tags, independent of the Version value encoding in `mvcc`
// although the bytes happen to match.
const TOMBSTONE: u8 = 0x00;
const LIVE: u8 = 0x01;

/// One committed Transaction read back from the WAL.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) commit_ts: u64,
    pub(crate) write_set: WriteSet,
}

/// An open WAL, positioned to append after its last valid record.
pub(crate) struct Wal {
    file: Box<dyn WalFile>,
    /// From the header: every record is above it.
    pub(crate) trimmed_up_to: u64,
}

impl Wal {
    /// Open the WAL in `file`, creating it if empty, and return every
    /// committed Transaction in it in Commit Timestamp order.
    ///
    /// - A file shorter than the header whose bytes start the expected
    ///   header, or a file no longer than the header holding only zeros
    ///   (a filesystem may keep the size of an unsynced write but not its
    ///   data), was cut off while being created, before any commit, and is
    ///   reinitialised. Any other short file is refused.
    /// - A wrong magic number or format version is refused and the file is
    ///   left untouched.
    /// - A header whose CRC32C does not match is corruption, and the file
    ///   is left untouched.
    /// - A bad record with no valid record after it is a torn write and is
    ///   truncated. A bad record followed by a valid one is corruption, and
    ///   open refuses rather than drop acknowledged commits.
    /// - A record whose Commit Timestamp does not exceed the previous one,
    ///   or `trimmed_up_to` for the first, is corruption.
    pub(crate) fn open(mut file: Box<dyn WalFile>) -> Result<(Self, Vec<Record>)> {
        let bytes = file.read_all()?;
        if cut_off_while_created(&bytes) {
            file.truncate(0)?;
            file.append(&encode_header(0))?;
            file.sync()?;
            file.sync_dir()?;
            return Ok((
                Self {
                    file,
                    trimmed_up_to: 0,
                },
                Vec::new(),
            ));
        }
        let trimmed_up_to = decode_header(&bytes)?;
        let (records, valid_len) = decode_records(&bytes, trimmed_up_to)?;
        if valid_len < bytes.len() {
            file.truncate(valid_len as u64)?;
        }
        // A record may have been written by a run that crashed before
        // syncing it. Sync before replaying, so the Node never serves a
        // commit that a later power loss could take back. The file may also
        // have been created by a run that crashed before syncing its
        // directory entry.
        file.sync()?;
        file.sync_dir()?;
        Ok((
            Self {
                file,
                trimmed_up_to,
            },
            records,
        ))
    }

    /// Append a record from [`encode_record`] and fsync it. Once this
    /// returns `Ok` the commit is Durable.
    ///
    /// On error the record may or may not be on disk, and must not be
    /// retried (ADR 0004).
    pub(crate) fn append(&mut self, record: &[u8]) -> std::io::Result<()> {
        self.file.append(record)?;
        self.file.sync()
    }

    /// Replace the WAL with a header whose `trimmed_up_to` is `up_to`, the
    /// newest record: the Storage Engine must have flushed every record.
    ///
    /// On error the WAL is the old or the new one, and must not be used
    /// again.
    pub(crate) fn trim(&mut self, up_to: u64) -> std::io::Result<()> {
        self.file.replace(&encode_header(up_to))?;
        self.trimmed_up_to = up_to;
        Ok(())
    }
}

/// Whether `bytes` is a WAL cut off while being created: part of a fresh
/// header, or only zeros (a filesystem may keep the size of an unsynced
/// write but not its data). The header is synced before any record is
/// appended, so no commit was acknowledged.
fn cut_off_while_created(bytes: &[u8]) -> bool {
    (bytes.len() < HEADER_LEN && encode_header(0).starts_with(bytes))
        || (bytes.len() <= HEADER_LEN && bytes.iter().all(|&b| b == 0))
}

fn encode_header(trimmed_up_to: u64) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&FORMAT_VERSION.to_be_bytes());
    out.extend_from_slice(&trimmed_up_to.to_be_bytes());
    let crc = crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// Check the header at the start of `bytes` and return its `trimmed_up_to`.
fn decode_header(bytes: &[u8]) -> Result<u64> {
    if bytes.len() < HEADER_LEN {
        return Err(Error::UnrecognisedWal(format!(
            "{} bytes long, shorter than a WAL header",
            bytes.len()
        )));
    }
    if bytes[..MAGIC.len()] != MAGIC {
        return Err(Error::UnrecognisedWal(
            "not a PalimpsestDB WAL (wrong magic number)".into(),
        ));
    }
    let version = read_u32(&bytes[MAGIC.len()..]);
    if version != FORMAT_VERSION {
        return Err(Error::UnrecognisedWal(format!(
            "format version {version}; this build reads version {FORMAT_VERSION}"
        )));
    }
    let (checked, crc) = bytes[..HEADER_LEN].split_at(HEADER_LEN - 4);
    if crc32c::crc32c(checked) != read_u32(crc) {
        return Err(Error::Corruption(
            "damaged WAL header (CRC32C mismatch)".into(),
        ));
    }
    Ok(read_u64(&bytes[MAGIC.len() + 4..]))
}

/// Every record after the header, and the length of the file up to the end
/// of the last one: anything after it is a torn write.
fn decode_records(bytes: &[u8], trimmed_up_to: u64) -> Result<(Vec<Record>, usize)> {
    let mut records = Vec::new();
    let mut last_ts = trimmed_up_to;
    let mut pos = HEADER_LEN;
    while pos < bytes.len() {
        let Some(body) = valid_body_at(bytes, pos) else {
            // Every commit is synced before the next is appended, so a
            // torn write is always the last record.
            if valid_record_after(bytes, pos, last_ts) {
                return Err(Error::Corruption(format!(
                    "bad WAL record at byte {pos} is followed by valid records"
                )));
            }
            break;
        };
        let record = decode_body(body)?;
        if record.commit_ts <= last_ts {
            return Err(Error::Corruption(format!(
                "WAL record at byte {pos} has Commit Timestamp {}, not above {last_ts} (the previous record's, or where the WAL was trimmed)",
                record.commit_ts
            )));
        }
        last_ts = record.commit_ts;
        records.push(record);
        pos += FRAME_LEN + body.len();
    }
    Ok((records, pos))
}

/// Whether a valid record starts anywhere after the bad record at `pos`,
/// which makes the damage mid-log rather than a torn write.
///
/// Searching every offset, rather than trusting the bad record's possibly
/// damaged length, prefers refusing to open over dropping a Durable commit;
/// a Document holding the bytes of a WAL record inside a torn write can make
/// it refuse needlessly.
///
/// Two cheap checks first skip the CRC32C at almost every offset, which
/// would otherwise make the search quadratic in the size of a torn record.
/// Commit Timestamps go up by one per record, so a Durable record after this
/// one has a timestamp of at most `max_ts`; and its writes fit in its length.
fn valid_record_after(bytes: &[u8], pos: usize, last_ts: u64) -> bool {
    let max_ts = last_ts + ((bytes.len() - pos) / (FRAME_LEN + MIN_BODY_LEN)) as u64;
    let plausible = |p: usize| {
        let Some(head) = bytes.get(p..p + FRAME_LEN + MIN_BODY_LEN) else {
            return false;
        };
        let len = read_u32(head) as usize;
        let ts = read_u64(&head[FRAME_LEN..]);
        let count = read_u32(&head[FRAME_LEN + 8..]) as usize;
        (1..=max_ts).contains(&ts) && count * MIN_WRITE_LEN <= len.saturating_sub(MIN_BODY_LEN)
    };
    (pos + 1..bytes.len()).any(|p| plausible(p) && valid_body_at(bytes, p).is_some())
}

/// The body of the record at `pos` if its length fits in the file and its
/// CRC32C matches.
fn valid_body_at(bytes: &[u8], pos: usize) -> Option<&[u8]> {
    let frame = bytes.get(pos..pos + FRAME_LEN)?;
    let len = read_u32(frame) as usize;
    let crc = read_u32(&frame[4..]);
    let body = bytes.get(pos + FRAME_LEN..pos + FRAME_LEN + len)?;
    (len >= MIN_BODY_LEN && crc32c::crc32c(body) == crc).then_some(body)
}

/// Decode a body whose CRC32C matched. A malformed one cannot be a torn
/// write, so it is corruption.
fn decode_body(body: &[u8]) -> Result<Record> {
    let malformed = || Error::Corruption("malformed WAL record".into());
    let mut reader = Reader { rest: body };
    let commit_ts = read_u64(reader.take(8).ok_or_else(malformed)?);
    let count = read_u32(reader.take(4).ok_or_else(malformed)?);
    let mut write_set = WriteSet::new();
    for _ in 0..count {
        let key = reader.length_prefixed().ok_or_else(malformed)?.to_vec();
        let value = match reader.take(1).ok_or_else(malformed)? {
            [TOMBSTONE] => None,
            [LIVE] => Some(reader.length_prefixed().ok_or_else(malformed)?.to_vec()),
            _ => return Err(malformed()),
        };
        write_set.insert(key, value);
    }
    if !reader.rest.is_empty() {
        return Err(malformed());
    }
    Ok(Record {
        commit_ts,
        write_set,
    })
}

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.rest.len() < n {
            return None;
        }
        let (head, rest) = self.rest.split_at(n);
        self.rest = rest;
        Some(head)
    }

    /// A length-prefixed byte string.
    fn length_prefixed(&mut self) -> Option<&'a [u8]> {
        let len = read_u32(self.take(4)?) as usize;
        self.take(len)
    }
}

/// The WAL Record of a commit. Fails with [`Error::TransactionTooLarge`] if
/// it would exceed 4 GiB; nothing has been written then.
pub(crate) fn encode_record<'a>(
    commit_ts: u64,
    writes: impl IntoIterator<Item = Write<'a>>,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    body.extend_from_slice(&commit_ts.to_be_bytes());
    body.extend_from_slice(&[0; 4]);
    let mut count: u32 = 0;
    for (key, value) in writes {
        push_length_prefixed(&mut body, key)?;
        match value {
            None => body.push(TOMBSTONE),
            Some(value) => {
                body.push(LIVE);
                push_length_prefixed(&mut body, value)?;
            }
        }
        count += 1;
    }
    body[8..12].copy_from_slice(&count.to_be_bytes());

    let mut out = Vec::with_capacity(FRAME_LEN + body.len());
    out.extend_from_slice(&len_as_u32(body.len())?.to_be_bytes());
    out.extend_from_slice(&crc32c::crc32c(&body).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

fn push_length_prefixed(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    out.extend_from_slice(&len_as_u32(bytes.len())?.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn len_as_u32(len: usize) -> Result<u32> {
    u32::try_from(len).map_err(|_| Error::TransactionTooLarge)
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().expect("4 bytes"))
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes[..8].try_into().expect("8 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(commit_ts: u64, writes: &[(&[u8], Option<&[u8]>)]) -> Vec<u8> {
        encode_record(commit_ts, writes.iter().copied()).unwrap()
    }

    /// A disk holding a WAL with `records` already written and synced.
    fn disk_with(records: &[Vec<u8>]) -> SimDisk {
        let disk = SimDisk::new();
        let mut bytes = encode_header(0);
        for r in records {
            bytes.extend_from_slice(r);
        }
        disk.set_contents(bytes);
        disk
    }

    fn open(disk: &SimDisk) -> Result<Vec<Record>> {
        Wal::open(Box::new(disk.file())).map(|(_, records)| records)
    }

    #[test]
    fn records_round_trip() {
        let disk = disk_with(&[
            record(1, &[(b"a", Some(b"1")), (b"b", None)]),
            record(2, &[]),
        ]);
        assert_eq!(
            open(&disk).unwrap(),
            vec![
                Record {
                    commit_ts: 1,
                    write_set: WriteSet::from([
                        (b"a".to_vec(), Some(b"1".to_vec())),
                        (b"b".to_vec(), None),
                    ]),
                },
                Record {
                    commit_ts: 2,
                    write_set: WriteSet::new()
                },
            ]
        );
    }

    #[test]
    fn appended_records_are_read_back() {
        let disk = SimDisk::new();
        let (mut wal, records) = Wal::open(Box::new(disk.file())).unwrap();
        assert_eq!(records, []);
        wal.append(&record(1, &[(b"k", Some(b"v"))])).unwrap();
        wal.append(&record(2, &[(b"k", None)])).unwrap();
        drop(wal);
        assert_eq!(open(&disk).unwrap().len(), 2);
    }

    #[test]
    fn trim_leaves_a_header_recording_where_it_cut() {
        let disk = SimDisk::new();
        let (mut wal, _) = Wal::open(Box::new(disk.file())).unwrap();
        wal.append(&record(1, &[(b"k", Some(b"v"))])).unwrap();
        wal.append(&record(2, &[(b"k", None)])).unwrap();
        wal.trim(2).unwrap();
        assert_eq!(disk.contents(), encode_header(2));
        wal.append(&record(3, &[])).unwrap();
        drop(wal);
        disk.power_loss(0);
        let (wal, records) = Wal::open(Box::new(disk.file())).unwrap();
        assert_eq!(wal.trimmed_up_to, 2);
        assert_eq!(records.iter().map(|r| r.commit_ts).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn a_damaged_header_is_corruption_and_left_untouched() {
        // A flipped bit raises trimmed_up_to from 0 to 1.
        let mut damaged = encode_header(0);
        damaged[MAGIC.len() + 4 + 7] ^= 1;
        let disk = SimDisk::new();
        disk.set_contents(damaged.clone());
        assert!(matches!(open(&disk), Err(Error::Corruption(_))));
        assert_eq!(disk.contents(), damaged);
    }

    #[test]
    fn a_record_not_above_trimmed_up_to_is_corruption() {
        for (ts, ok) in [(5, false), (6, true)] {
            let disk = SimDisk::new();
            disk.set_contents([encode_header(5), record(ts, &[])].concat());
            assert_eq!(open(&disk).is_ok(), ok, "record {ts} after a trim at 5");
        }
    }

    #[test]
    fn creates_header_and_syncs_directory() {
        let disk = SimDisk::new();
        open(&disk).unwrap();
        disk.power_loss(0);
        assert_eq!(
            disk.contents(),
            encode_header(0),
            "the file survives power loss"
        );
    }

    #[test]
    fn torn_tail_is_truncated() {
        let good = record(1, &[(b"a", Some(b"1"))]);
        let torn = record(2, &[(b"b", Some(b"2"))]);
        for cut in 1..torn.len() {
            let disk = disk_with(&[good.clone(), torn[..cut].to_vec()]);
            assert_eq!(open(&disk).unwrap().len(), 1, "cut at {cut}");
            assert_eq!(
                disk.contents().len(),
                HEADER_LEN + good.len(),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn zeroed_tail_is_truncated() {
        let good = record(1, &[(b"a", Some(b"1"))]);
        let disk = disk_with(&[good.clone(), vec![0; 100]]);
        assert_eq!(open(&disk).unwrap().len(), 1);
        assert_eq!(disk.contents().len(), HEADER_LEN + good.len());
    }

    #[test]
    fn corruption_followed_by_valid_records_refuses_to_open() {
        let mut bad = record(1, &[(b"a", Some(b"1"))]);
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        let disk = disk_with(&[bad, record(2, &[(b"b", Some(b"2"))])]);
        let before = disk.contents();
        assert!(matches!(open(&disk), Err(Error::Corruption(_))));
        assert_eq!(disk.contents(), before, "nothing truncated");
    }

    #[test]
    fn corruption_followed_by_an_older_record_refuses_to_open() {
        let mut bad = record(2, &[(b"a", Some(b"1"))]);
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        let disk = disk_with(&[record(1, &[]), bad, record(1, &[])]);
        assert!(matches!(open(&disk), Err(Error::Corruption(_))));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a wall-clock bound on replay time"
    )]
    fn a_large_torn_record_is_truncated_quickly() {
        // Small integers in arrays: BSON full of bytes that read as lengths
        // of about 320 KB, and (for int64s) as small Commit Timestamps.
        let int32s: Vec<i32> = vec![5; 150_000];
        let int64s: Vec<i64> = vec![5; 100_000];
        let document = bson::doc! { "a": int32s, "b": int64s }.to_vec().unwrap();
        let whole = record(2, &[(b"k", Some(&document))]);
        let torn = whole[..whole.len() / 2].to_vec();
        let disk = disk_with(&[record(1, &[]), torn]);
        let started = std::time::Instant::now();
        assert_eq!(open(&disk).unwrap().len(), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn non_increasing_commit_timestamp_is_corruption() {
        for second in [1, 0] {
            let disk = disk_with(&[record(1, &[]), record(second, &[])]);
            assert!(matches!(open(&disk), Err(Error::Corruption(_))), "{second}");
        }
    }

    #[test]
    fn wrong_magic_or_version_is_refused_and_left_untouched() {
        let mut wrong_magic = b"NOTAWAL!".to_vec();
        wrong_magic.extend_from_slice(&FORMAT_VERSION.to_be_bytes());
        wrong_magic.extend_from_slice(b"someone else's data");
        let older = [&MAGIC[..], &1u32.to_be_bytes(), &[0; 12]].concat();
        let newer = [&MAGIC[..], &(FORMAT_VERSION + 1).to_be_bytes(), &[0; 12]].concat();
        for bytes in [wrong_magic, older, newer] {
            let disk = SimDisk::new();
            disk.set_contents(bytes.clone());
            assert!(matches!(open(&disk), Err(Error::UnrecognisedWal(_))));
            assert_eq!(disk.contents(), bytes);
        }
    }

    #[test]
    fn partial_header_is_reinitialised() {
        for cut in 0..HEADER_LEN {
            let disk = SimDisk::new();
            disk.set_contents(encode_header(0)[..cut].to_vec());
            assert!(open(&disk).unwrap().is_empty(), "cut at {cut}");
            assert_eq!(disk.contents(), encode_header(0));
        }
        // The size reached disk but the data did not.
        for len in 1..=HEADER_LEN {
            let disk = SimDisk::new();
            disk.set_contents(vec![0; len]);
            assert!(open(&disk).unwrap().is_empty(), "{len} zeros");
            assert_eq!(disk.contents(), encode_header(0));
        }
    }

    #[test]
    fn other_short_file_is_refused() {
        let disk = SimDisk::new();
        disk.set_contents(b"hello".to_vec());
        assert!(matches!(open(&disk), Err(Error::UnrecognisedWal(_))));
        assert_eq!(disk.contents(), b"hello");
    }

    /// The file layout in this module's doc comment, written out by hand:
    /// a WAL written by an older build of this format version must still
    /// open. The CRC was
    /// computed with a separate bitwise CRC32C, not the `crc32c` crate.
    #[test]
    fn file_layout_matches_the_documented_bytes() {
        #[rustfmt::skip]
        let trimmed_header = [
            &b"PSDBWAL\0"[..],               // magic
            &[0, 0, 0, 2],                   // format version 2
            &[0, 0, 0, 0, 0, 0, 0x01, 0x02], // trimmed_up_to 258
            &[0xB8, 0x1B, 0x6D, 0xB7],       // CRC32C of the above
        ]
        .concat();
        assert_eq!(encode_header(258), trimmed_header);
        #[rustfmt::skip]
        let expected = [
            &[0, 0, 0, 29][..],         // body length
            &[0xD4, 0x48, 0x61, 0x21],  // CRC32C of the body
            &[0, 0, 0, 0, 0, 0, 0, 1],  // body: Commit Timestamp 1
            &[0, 0, 0, 2],              //   2 writes
            &[0, 0, 0, 1], b"a",        //   key "a"
            &[0x01, 0, 0, 0, 1], b"1",  //     live, value "1"
            &[0, 0, 0, 1], b"b",        //   key "b"
            &[0x00],                    //     tombstone
        ]
        .concat();
        let writes: [(&[u8], Option<&[u8]>); 2] = [(b"a", Some(b"1")), (b"b", None)];
        assert_eq!(record(1, &writes), expected);
        let mut file = encode_header(0);
        file.extend_from_slice(&expected);
        let disk = SimDisk::new();
        disk.set_contents(file);
        assert_eq!(
            open(&disk).unwrap(),
            [Record {
                commit_ts: 1,
                write_set: WriteSet::from([
                    (b"a".to_vec(), Some(b"1".to_vec())),
                    (b"b".to_vec(), None),
                ]),
            }]
        );
    }
}
