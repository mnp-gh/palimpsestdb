//! Order-preserving key encoding (ADR 0008).
//!
//! A **logical key** names one thing that has Versions: a Document, an
//! Index entry, or a Catalog entry. A **physical key** is a logical key plus
//! an inverted Commit Timestamp, so the newest Version of a key sorts first.

use bson::Bson;
use psdb_storage::KeyRange;

use crate::error::{Error, Result};

/// The reserved system Namespace: the Catalog (ADR 0006) and unversioned
/// Database Layer state.
pub(crate) const SYSTEM_NAMESPACE: u32 = 0;
/// Unversioned Database Layer state, such as `applied_up_to`.
const STATE_COLLECTION: u32 = 0;
/// The component naming the `applied_up_to` entry in [`STATE_COLLECTION`].
/// Part of the on-disk layout (ADR 0008): never change it.
const APPLIED_UP_TO: &[u8] = b"applied_up_to";
const NAMESPACES_COLLECTION: u32 = 1;
const COLLECTIONS_COLLECTION: u32 = 2;
const NAMESPACE_IDS_COLLECTION: u32 = 3;
const COLLECTION_IDS_COLLECTION: u32 = 4;
const INDEXES_COLLECTION: u32 = 5;

/// The component that starts every Index entry key in a Collection. It
/// sorts below every Document ID tag, so a Collection's Index entries and
/// its Documents never share a range.
const INDEX_ENTRIES: u8 = 0x00;

/// The largest encoded Document ID accepted, in bytes.
pub const MAX_ID_BYTES: usize = 1024;

/// Null and missing, in Index keys only: below every other type, as in
/// MongoDB.
const TAG_NULL: u8 = 0x05;
const TAG_INTEGER: u8 = 0x10;
/// A double, in Index keys only. An Index on a `double` field keys only
/// doubles, so the tag never has to order against [`TAG_INTEGER`].
const TAG_DOUBLE: u8 = 0x11;
const TAG_STRING: u8 = 0x20;
const TAG_BINARY: u8 = 0x30;
const TAG_OBJECT_ID: u8 = 0x40;
const TAG_BOOLEAN: u8 = 0x50;
const TAG_DATE_TIME: u8 = 0x60;

const TIMESTAMP_BYTES: usize = 8;

/// The key prefix shared by every logical key in one Collection.
pub(crate) fn collection_prefix(namespace_id: u32, collection_id: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(8);
    key.extend_from_slice(&namespace_id.to_be_bytes());
    key.extend_from_slice(&collection_id.to_be_bytes());
    key
}

/// Whether `logical` is in the system Namespace: the Catalog or
/// unversioned state.
pub(crate) fn is_system_key(logical: &[u8]) -> bool {
    logical.starts_with(&SYSTEM_NAMESPACE.to_be_bytes())
}

pub(crate) fn is_namespace_entry(logical: &[u8]) -> bool {
    logical.starts_with(&namespaces_prefix())
}

/// The Namespace ID in the key of a Collection entry, if `logical` is one.
pub(crate) fn collection_entry_namespace(logical: &[u8]) -> Option<u32> {
    let rest = logical
        .strip_prefix(collection_prefix(SYSTEM_NAMESPACE, COLLECTIONS_COLLECTION).as_slice())?;
    Some(u32::from_be_bytes(*rest.first_chunk::<4>()?))
}

/// The Namespace and Collection IDs of a Document or Index entry key.
pub(crate) fn data_collection(logical: &[u8]) -> Option<(u32, u32)> {
    if is_system_key(logical) {
        return None;
    }
    let (namespace, rest) = logical.split_first_chunk::<4>()?;
    let (collection, _) = rest.split_first_chunk::<4>()?;
    Some((
        u32::from_be_bytes(*namespace),
        u32::from_be_bytes(*collection),
    ))
}

/// The Namespace, Collection and Index IDs in the key of an Index Catalog
/// entry, if `logical` is one.
pub(crate) fn index_catalog_ids(logical: &[u8]) -> Option<(u32, u32, u32)> {
    let rest =
        logical.strip_prefix(collection_prefix(SYSTEM_NAMESPACE, INDEXES_COLLECTION).as_slice())?;
    let (&[namespace, collection, index], _) = rest.as_chunks::<4>() else {
        return None;
    };
    Some((
        u32::from_be_bytes(namespace),
        u32::from_be_bytes(collection),
        u32::from_be_bytes(index),
    ))
}

/// The Namespace, Collection and Index IDs of an Index entry key.
pub(crate) fn index_entry_ids(logical: &[u8]) -> Option<(u32, u32, u32)> {
    let (namespace, collection) = data_collection(logical)?;
    let (&INDEX_ENTRIES, rest) = logical[8..].split_first()? else {
        return None;
    };
    Some((
        namespace,
        collection,
        u32::from_be_bytes(*rest.first_chunk::<4>()?),
    ))
}

/// The Collection prefix of `logical` if it is a Document key, not an
/// Index entry or a Catalog entry.
pub(crate) fn document_collection_prefix(logical: &[u8]) -> Option<&[u8]> {
    let (prefix, rest) = logical.split_at_checked(8)?;
    let user_namespace = prefix[..4] != SYSTEM_NAMESPACE.to_be_bytes();
    (user_namespace && rest.first().is_some_and(|&b| b != INDEX_ENTRIES)).then_some(prefix)
}

/// Every Document of a Collection, without its Index entries.
pub(crate) fn documents_range(namespace_id: u32, collection_id: u32) -> KeyRange {
    let prefix = collection_prefix(namespace_id, collection_id);
    let all = KeyRange::prefix(&prefix);
    let start = [prefix.as_slice(), &[INDEX_ENTRIES + 1]].concat();
    KeyRange::new(
        start,
        all.end.expect("a Collection prefix has an upper bound"),
    )
}

/// The key prefix shared by every entry of one Index.
pub(crate) fn index_prefix(namespace_id: u32, collection_id: u32, index_id: u32) -> Vec<u8> {
    let mut key = collection_prefix(namespace_id, collection_id);
    key.push(INDEX_ENTRIES);
    key.extend_from_slice(&index_id.to_be_bytes());
    key
}

/// The logical key of a Document.
pub(crate) fn document_key(namespace_id: u32, collection_id: u32, id: &Bson) -> Result<Vec<u8>> {
    let mut key = collection_prefix(namespace_id, collection_id);
    let start = key.len();
    encode_id(id, &mut key)?;
    if key.len() - start > MAX_ID_BYTES {
        return Err(Error::InvalidId(format!(
            "encoded _id exceeds {MAX_ID_BYTES} bytes"
        )));
    }
    Ok(key)
}

/// The prefix of every Namespace entry in the Catalog.
pub(crate) fn namespaces_prefix() -> Vec<u8> {
    collection_prefix(SYSTEM_NAMESPACE, NAMESPACES_COLLECTION)
}

/// The logical key of a Namespace entry in the Catalog.
pub(crate) fn namespace_entry_key(name: &str) -> Vec<u8> {
    let mut key = namespaces_prefix();
    push_escaped(&mut key, name.as_bytes());
    key
}

/// The prefix of every Collection entry of one Namespace in the Catalog.
pub(crate) fn collections_prefix(namespace_id: u32) -> Vec<u8> {
    let mut key = collection_prefix(SYSTEM_NAMESPACE, COLLECTIONS_COLLECTION);
    key.extend_from_slice(&namespace_id.to_be_bytes());
    key
}

/// The logical key of a Collection entry in the Catalog.
pub(crate) fn collection_entry_key(namespace_id: u32, name: &str) -> Vec<u8> {
    let mut key = collections_prefix(namespace_id);
    push_escaped(&mut key, name.as_bytes());
    key
}

/// The prefix of every Index Catalog entry, of every Collection.
pub(crate) fn index_catalogs_prefix() -> Vec<u8> {
    collection_prefix(SYSTEM_NAMESPACE, INDEXES_COLLECTION)
}

/// The prefix of every Index Catalog entry of one Collection (ADR 0014).
pub(crate) fn index_catalog_prefix(namespace_id: u32, collection_id: u32) -> Vec<u8> {
    let mut key = index_catalogs_prefix();
    key.extend_from_slice(&namespace_id.to_be_bytes());
    key.extend_from_slice(&collection_id.to_be_bytes());
    key
}

/// The logical key of an Index's Catalog entry. Index IDs are big-endian,
/// so a Collection's Indexes sort in the order they were created.
pub(crate) fn index_catalog_key(namespace_id: u32, collection_id: u32, index_id: u32) -> Vec<u8> {
    let mut key = index_catalog_prefix(namespace_id, collection_id);
    key.extend_from_slice(&index_id.to_be_bytes());
    key
}

/// Whether `logical` is a Namespace, Collection or Index Catalog entry (or
/// a prefix of them), the keys the Catalog cache holds. Checked on every
/// read, so it allocates nothing.
pub(crate) fn is_catalog_entry_key(logical: &[u8]) -> bool {
    let Some((namespace, rest)) = logical.split_first_chunk::<4>() else {
        return false;
    };
    let Some((collection, _)) = rest.split_first_chunk::<4>() else {
        return false;
    };
    u32::from_be_bytes(*namespace) == SYSTEM_NAMESPACE
        && matches!(
            u32::from_be_bytes(*collection),
            NAMESPACES_COLLECTION | COLLECTIONS_COLLECTION | INDEXES_COLLECTION
        )
}

/// The key that marks a Namespace ID as used, forever (ADR 0006).
pub(crate) fn namespace_id_key(id: u32) -> Vec<u8> {
    let mut key = collection_prefix(SYSTEM_NAMESPACE, NAMESPACE_IDS_COLLECTION);
    key.extend_from_slice(&id.to_be_bytes());
    key
}

/// The key that marks a Collection ID in a Namespace as used, forever
/// (ADR 0006).
pub(crate) fn collection_id_key(namespace_id: u32, id: u32) -> Vec<u8> {
    let mut key = collection_prefix(SYSTEM_NAMESPACE, COLLECTION_IDS_COLLECTION);
    key.extend_from_slice(&namespace_id.to_be_bytes());
    key.extend_from_slice(&id.to_be_bytes());
    key
}

/// The unversioned key holding the Commit Timestamp of the newest commit
/// Applied to the engine (ADR 0004).
pub(crate) fn applied_up_to_key() -> Vec<u8> {
    let mut key = collection_prefix(SYSTEM_NAMESPACE, STATE_COLLECTION);
    key.extend_from_slice(APPLIED_UP_TO);
    key
}

/// Append the encoding of a Document ID. Rejects types that are not valid
/// Document IDs.
pub(crate) fn encode_id(id: &Bson, out: &mut Vec<u8>) -> Result<()> {
    match id {
        Bson::Int32(n) => push_integer(out, i64::from(*n)),
        Bson::Int64(n) => push_integer(out, *n),
        Bson::String(s) => {
            out.push(TAG_STRING);
            push_escaped(out, s.as_bytes());
        }
        Bson::Binary(b) => {
            out.push(TAG_BINARY);
            out.push(u8::from(b.subtype));
            push_escaped(out, &b.bytes);
        }
        Bson::ObjectId(oid) => {
            out.push(TAG_OBJECT_ID);
            out.extend_from_slice(&oid.bytes());
        }
        Bson::Boolean(b) => {
            out.push(TAG_BOOLEAN);
            out.push(u8::from(*b));
        }
        Bson::DateTime(dt) => {
            out.push(TAG_DATE_TIME);
            out.extend_from_slice(&flip_sign(dt.timestamp_millis()));
        }
        other => {
            return Err(Error::InvalidId(format!(
                "{:?} cannot be an _id; use an integer, string, binary (such as a UUID), ObjectId, boolean or date",
                other.element_type()
            )));
        }
    }
    Ok(())
}

/// Append the Index key component for null or a missing field.
pub(crate) fn push_null(out: &mut Vec<u8>) {
    out.push(TAG_NULL);
}

/// Whether an Index key component is the one for null or missing.
pub(crate) fn is_null(component: &[u8]) -> bool {
    component == [TAG_NULL]
}

/// Append an integer component, as for a Document ID.
pub(crate) fn push_integer(out: &mut Vec<u8>, n: i64) {
    out.push(TAG_INTEGER);
    out.extend_from_slice(&flip_sign(n));
}

/// Append a double Index key component that sorts in numeric order, with
/// -0.0 and 0.0 the same. NaN has no place in the order; callers leave it
/// out.
pub(crate) fn push_double(out: &mut Vec<u8>, f: f64) {
    debug_assert!(!f.is_nan());
    let bits = if f == 0.0 { 0 } else { f.to_bits() };
    // Positive: set the sign bit so they sort above negatives. Negative:
    // invert everything so larger magnitudes sort lower.
    let ordered = if bits >> 63 == 0 {
        bits | (1 << 63)
    } else {
        !bits
    };
    out.push(TAG_DOUBLE);
    out.extend_from_slice(&ordered.to_be_bytes());
}

/// The first byte of every component of the same type as `component`, so
/// a range scan can stay within one type.
pub(crate) fn type_tag(component: &[u8]) -> u8 {
    component[0]
}

/// Big-endian bytes of `n` with the sign bit flipped, so negative numbers
/// sort before positive ones.
fn flip_sign(n: i64) -> [u8; 8] {
    (n.cast_unsigned() ^ (1 << 63)).to_be_bytes()
}

/// Append `bytes` with each `0x00` escaped as `0x00 0xFF`, then the
/// terminator `0x00 0x00`. The terminator sorts below any escaped byte, so a
/// shorter string sorts first and no encoding is a prefix of another.
fn push_escaped(out: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        out.push(b);
        if b == 0x00 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0x00, 0x00]);
}

/// Whether every physical key of `logical` fits a Storage Engine
/// ([`MAX_KEY_BYTES`](psdb_storage::MAX_KEY_BYTES)).
pub(crate) fn fits_engine(logical: &[u8]) -> bool {
    logical.len() + TIMESTAMP_BYTES <= psdb_storage::MAX_KEY_BYTES
}

/// The physical key of the Version of `logical` committed at `commit_ts`.
pub(crate) fn physical_key(logical: &[u8], commit_ts: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(logical.len() + TIMESTAMP_BYTES);
    key.extend_from_slice(logical);
    key.extend_from_slice(&(!commit_ts).to_be_bytes());
    key
}

/// Split a physical key into its logical key and Commit Timestamp.
pub(crate) fn split_physical(physical: &[u8]) -> Result<(&[u8], u64)> {
    let (logical, inverted_ts) = physical
        .split_last_chunk::<TIMESTAMP_BYTES>()
        .ok_or_else(|| Error::Corruption("physical key shorter than a timestamp".into()))?;
    Ok((logical, !u64::from_be_bytes(*inverted_ts)))
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use bson::{Binary, Bson, DateTime, oid::ObjectId, spec::BinarySubtype};
    use proptest::prelude::*;

    use super::*;

    fn encode(id: &Bson) -> Vec<u8> {
        let mut out = Vec::new();
        encode_id(id, &mut out).unwrap();
        out
    }

    /// The order ADR 0008 promises, written independently of the encoding.
    fn reference_cmp(a: &Bson, b: &Bson) -> Ordering {
        fn rank(v: &Bson) -> u8 {
            match v {
                Bson::Int32(_) | Bson::Int64(_) => 0,
                Bson::String(_) => 1,
                Bson::Binary(_) => 2,
                Bson::ObjectId(_) => 3,
                Bson::Boolean(_) => 4,
                Bson::DateTime(_) => 5,
                _ => unreachable!(),
            }
        }
        fn int(v: &Bson) -> i64 {
            match v {
                Bson::Int32(n) => i64::from(*n),
                Bson::Int64(n) => *n,
                _ => unreachable!(),
            }
        }
        match (a, b) {
            _ if rank(a) != rank(b) => rank(a).cmp(&rank(b)),
            (Bson::String(x), Bson::String(y)) => x.as_bytes().cmp(y.as_bytes()),
            (Bson::Binary(x), Bson::Binary(y)) => {
                (u8::from(x.subtype), &x.bytes).cmp(&(u8::from(y.subtype), &y.bytes))
            }
            (Bson::ObjectId(x), Bson::ObjectId(y)) => x.bytes().cmp(&y.bytes()),
            (Bson::Boolean(x), Bson::Boolean(y)) => x.cmp(y),
            (Bson::DateTime(x), Bson::DateTime(y)) => {
                x.timestamp_millis().cmp(&y.timestamp_millis())
            }
            _ => int(a).cmp(&int(b)),
        }
    }

    fn any_id() -> impl Strategy<Value = Bson> {
        // Small alphabets with 0x00 make escapes and shared prefixes common.
        let text = prop::collection::vec(prop::sample::select(vec!['\0', 'a', 'b', 'é']), 0..4)
            .prop_map(|cs| cs.into_iter().collect::<String>());
        let bytes = prop::collection::vec(prop::sample::select(vec![0u8, 1, 0xFF]), 0..4);
        prop_oneof![
            any::<i32>().prop_map(Bson::Int32),
            any::<i64>().prop_map(Bson::Int64),
            (-3i64..3).prop_map(Bson::Int64),
            text.prop_map(Bson::String),
            (prop::sample::select(vec![0u8, 4]), bytes).prop_map(|(st, bytes)| {
                Bson::Binary(Binary {
                    subtype: BinarySubtype::from(st),
                    bytes,
                })
            }),
            any::<[u8; 16]>().prop_map(|b| Bson::Binary(Binary {
                subtype: BinarySubtype::Uuid,
                bytes: b.to_vec(),
            })),
            any::<[u8; 12]>().prop_map(|b| Bson::ObjectId(ObjectId::from_bytes(b))),
            any::<bool>().prop_map(Bson::Boolean),
            any::<i64>().prop_map(|ms| Bson::DateTime(DateTime::from_millis(ms))),
        ]
    }

    proptest! {
        #[test]
        fn encoding_preserves_order(a in any_id(), b in any_id()) {
            prop_assert_eq!(encode(&a).cmp(&encode(&b)), reference_cmp(&a, &b));
        }

        #[test]
        fn encoding_is_prefix_free(a in any_id(), b in any_id()) {
            let (ea, eb) = (encode(&a), encode(&b));
            if ea != eb {
                prop_assert!(!eb.starts_with(&ea) && !ea.starts_with(&eb));
            }
        }

        #[test]
        fn versions_never_interleave(a in any_id(), b in any_id(), ta: u64, tb: u64) {
            let (ka, kb) = (document_key(1, 1, &a).unwrap(), document_key(1, 1, &b).unwrap());
            prop_assume!(ka != kb);
            // Every Version of the smaller key sorts before every Version of the larger.
            prop_assert_eq!(physical_key(&ka, ta).cmp(&physical_key(&kb, tb)), ka.cmp(&kb));
        }

        #[test]
        fn physical_key_round_trips(a in any_id(), ts: u64) {
            let logical = document_key(3, 9, &a).unwrap();
            let physical = physical_key(&logical, ts);
            prop_assert_eq!(split_physical(&physical).unwrap(), (logical.as_slice(), ts));
        }
    }

    proptest! {
        #[test]
        fn double_components_sort_numerically(a: f64, b: f64) {
            prop_assume!(!a.is_nan() && !b.is_nan());
            let (mut ea, mut eb) = (Vec::new(), Vec::new());
            push_double(&mut ea, a);
            push_double(&mut eb, b);
            prop_assert_eq!(ea.cmp(&eb), a.partial_cmp(&b).unwrap());
        }
    }

    #[test]
    fn null_sorts_below_every_other_type() {
        let mut null = Vec::new();
        push_null(&mut null);
        for id in [
            Bson::Int64(i64::MIN),
            Bson::String(String::new()),
            Bson::Boolean(false),
        ] {
            assert!(null < encode(&id));
        }
        let mut min_double = Vec::new();
        push_double(&mut min_double, f64::NEG_INFINITY);
        assert!(null < min_double);
    }

    #[test]
    fn newer_versions_sort_first() {
        let key = document_key(1, 1, &Bson::Int32(7)).unwrap();
        assert!(physical_key(&key, 10) < physical_key(&key, 9));
    }

    #[test]
    fn int32_and_int64_are_the_same_id() {
        assert_eq!(encode(&Bson::Int32(5)), encode(&Bson::Int64(5)));
    }

    #[test]
    fn a_logical_key_fits_the_engine_with_its_eight_timestamp_bytes() {
        let longest_logical = psdb_storage::MAX_KEY_BYTES - 8;
        assert!(fits_engine(&vec![0; longest_logical]));
        assert!(!fits_engine(&vec![0; longest_logical + 1]));
    }

    #[test]
    fn rejects_non_id_types() {
        for id in [
            Bson::Double(1.0),
            Bson::Null,
            Bson::Array(vec![]),
            Bson::Document(bson::Document::new()),
        ] {
            assert!(
                matches!(encode_id(&id, &mut Vec::new()), Err(Error::InvalidId(_))),
                "{id:?}"
            );
        }
    }

    #[test]
    fn rejects_oversized_id() {
        let id = Bson::String("x".repeat(MAX_ID_BYTES));
        assert!(matches!(document_key(1, 1, &id), Err(Error::InvalidId(_))));
    }

    /// Stored keys outlive the code: these bytes are written out from
    /// ADR 0008 by hand, not by the encoder, so a change to the layout fails
    /// here even if every encoder and decoder changes with it.
    #[test]
    fn key_layout_matches_adr_0008_byte_for_byte() {
        // A Document's key in Namespace 7, Collection 9. Integers and dates
        // flip the sign bit (0x80 here), so negatives sort first.
        let in_collection_7_9 = |id: &[u8]| [&[0, 0, 0, 7, 0, 0, 0, 9][..], id].concat();
        assert_eq!(
            document_key(7, 9, &Bson::Int32(5)).unwrap(),
            in_collection_7_9(&[0x10, 0x80, 0, 0, 0, 0, 0, 0, 5])
        );
        assert_eq!(
            document_key(7, 9, &Bson::Int64(-1)).unwrap(),
            in_collection_7_9(&[0x10, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])
        );
        assert_eq!(
            document_key(7, 9, &Bson::String("a\0b".into())).unwrap(),
            in_collection_7_9(&[0x20, b'a', 0x00, 0xFF, b'b', 0x00, 0x00])
        );
        let uuid = Binary {
            subtype: BinarySubtype::Uuid,
            bytes: vec![1, 0],
        };
        assert_eq!(
            document_key(7, 9, &Bson::Binary(uuid)).unwrap(),
            in_collection_7_9(&[0x30, 0x04, 0x01, 0x00, 0xFF, 0x00, 0x00])
        );
        assert_eq!(
            document_key(7, 9, &Bson::ObjectId(ObjectId::from_bytes([3; 12]))).unwrap(),
            in_collection_7_9(&[[0x40].as_slice(), &[3; 12]].concat())
        );
        assert_eq!(
            document_key(7, 9, &Bson::Boolean(true)).unwrap(),
            in_collection_7_9(&[0x50, 0x01])
        );
        assert_eq!(
            document_key(7, 9, &Bson::DateTime(DateTime::from_millis(1))).unwrap(),
            in_collection_7_9(&[0x60, 0x80, 0, 0, 0, 0, 0, 0, 1])
        );

        let component = |push: fn(&mut Vec<u8>)| {
            let mut out = Vec::new();
            push(&mut out);
            out
        };
        assert_eq!(component(push_null), [0x05]);
        assert_eq!(
            component(|out| push_double(out, 1.0)),
            [0x11, 0xBF, 0xF0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            component(|out| push_double(out, -1.0)),
            [0x11, 0x40, 0x0F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
        assert_eq!(
            component(|out| push_double(out, -0.0)),
            [0x11, 0x80, 0, 0, 0, 0, 0, 0, 0]
        );

        assert_eq!(
            physical_key(b"k", 1),
            [b'k', 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]
        );
        assert_eq!(
            index_prefix(7, 9, 3),
            [0, 0, 0, 7, 0, 0, 0, 9, 0x00, 0, 0, 0, 3]
        );
        assert_eq!(
            namespace_entry_key("shop"),
            [0, 0, 0, 0, 0, 0, 0, 1, b's', b'h', b'o', b'p', 0, 0]
        );
        assert_eq!(
            collection_entry_key(7, "c"),
            [0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 7, b'c', 0, 0]
        );
        assert_eq!(namespace_id_key(7), [0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 7]);
        assert_eq!(
            collection_id_key(7, 9),
            [0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 7, 0, 0, 0, 9]
        );
        assert_eq!(
            index_catalog_key(7, 9, 3),
            [0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 7, 0, 0, 0, 9, 0, 0, 0, 3]
        );
        assert_eq!(
            applied_up_to_key(),
            [&[0; 8][..], b"applied_up_to"].concat()
        );
    }
}
