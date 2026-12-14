//! Keys of the in-memory pending indexes, and the canonical value encoding.
//!
//! Facts written since the last checkpoint are indexed in memory by entity
//! (EAVT) and by attribute (AEVT) over their UUIDs and strings, mapping to the
//! fact's position in `FactStorage`'s pending list. Committed facts are read
//! through the on-disk covering indexes instead ([`crate::storage::keys`]).

use crate::graph::types::{Attribute, EntityId, Fact, Value};

// ─── Canonical Value Encoding ───────────────────────────────────────────────

/// Encode a `Value` to bytes that preserve sort order across all variants.
///
/// Discriminant assignment (first byte):
///   0x00 = Null, 0x01 = Boolean, 0x02 = Integer, 0x03 = Float,
///   0x04 = String, 0x05 = Keyword, 0x06 = Ref
///
/// Within each type, big-endian layout ensures byte-wise comparison matches
/// the natural order of the type.
///
/// Except for NaN (#688). Every NaN encodes to `0x03` followed by
/// `0x7FF8_0000_0000_0000`, without the sign transform the other floats get.
/// Those are also the bytes of the negative subnormal
/// `f64::from_bits(0x8007_FFFF_FFFF_FFFF)` (about `-1.1125e-308`), so NaN sorts
/// among the negative subnormals, before `-0.0` and every positive float, and
/// is byte-equal to that one value. `Value::cmp` and the on-disk keys
/// ([`crate::storage::keys`]) instead put NaN after `+∞`. The encoding matches
/// v2's v7 index keys, so it stays as it is: don't build a range scan by value
/// on these bytes that assumes NaN sorts last, or an equality that must tell
/// NaN from that subnormal.
pub fn encode_value(v: &Value) -> Vec<u8> {
    match v {
        Value::Null => vec![0x00],
        Value::Boolean(b) => vec![0x01, *b as u8],
        Value::Integer(n) => {
            let mut bytes = Vec::with_capacity(9);
            bytes.push(0x02);
            // Flip the sign bit so that negative numbers sort before positive
            // after unsigned byte comparison: MIN..=-1 maps to 0..0x7FFF...,
            // 0..=MAX maps to 0x8000...=0xFFFF...
            let bits = (*n).cast_unsigned() ^ 0x8000_0000_0000_0000;
            bytes.extend_from_slice(&bits.to_be_bytes());
            bytes
        }
        Value::Float(f) => {
            let mut bytes = Vec::with_capacity(9);
            bytes.push(0x03);
            let bits = if f.is_nan() {
                // Canonicalize all NaN to a single bit pattern. It is not
                // sign-transformed, so NaN sorts among the negative subnormals.
                0x7FF8_0000_0000_0000u64
            } else {
                let raw = f.to_bits();
                if raw >> 63 == 0 {
                    raw ^ 0x8000_0000_0000_0000 // positive: flip sign bit
                } else {
                    !raw // negative: flip all bits
                }
            };
            bytes.extend_from_slice(&bits.to_be_bytes());
            bytes
        }
        Value::String(s) => {
            let mut bytes = Vec::with_capacity(s.len().saturating_add(1));
            bytes.push(0x04);
            bytes.extend_from_slice(s.as_bytes());
            bytes
        }
        Value::Keyword(k) => {
            let mut bytes = Vec::with_capacity(k.len().saturating_add(1));
            bytes.push(0x05);
            bytes.extend_from_slice(k.as_bytes());
            bytes
        }
        Value::Ref(id) => {
            let mut bytes = Vec::with_capacity(17);
            bytes.push(0x06);
            bytes.extend_from_slice(id.as_bytes());
            bytes
        }
        // Each element's length keeps the boundaries, so equal encodings
        // mean equal elements, one by one (#316).
        Value::Set(set) => {
            let mut bytes = vec![0x07];
            for e in set {
                let enc = encode_value(e);
                let len = u32::try_from(enc.len()).unwrap_or(u32::MAX);
                bytes.extend_from_slice(&len.to_be_bytes());
                bytes.extend_from_slice(&enc);
            }
            bytes
        }
    }
}

// ─── Index Key Types ─────────────────────────────────────────────────────────

/// EAVT: sort by (Entity, Attribute, ValidFrom, ValidTo, TxCount, ValueBytes, Asserted)
///
/// `value_bytes` and `asserted` come last so entity/attribute range scans keep
/// their order; they keep facts that differ only in value or assert/retract
/// from colliding (#371, #287).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EavtKey {
    pub entity: EntityId,
    pub attribute: Attribute,
    pub valid_from: i64,
    pub valid_to: i64,
    pub tx_count: u64,
    pub value_bytes: Vec<u8>,
    pub asserted: bool,
}

/// AEVT: sort by (Attribute, Entity, ValidFrom, ValidTo, TxCount, ValueBytes, Asserted)
///
/// `value_bytes` and `asserted` come last so entity/attribute range scans keep
/// their order; they keep facts that differ only in value or assert/retract
/// from colliding (#371, #287).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AevtKey {
    pub attribute: Attribute,
    pub entity: EntityId,
    pub valid_from: i64,
    pub valid_to: i64,
    pub tx_count: u64,
    pub value_bytes: Vec<u8>,
    pub asserted: bool,
}

impl EavtKey {
    pub fn from_fact(f: &Fact) -> Self {
        EavtKey {
            entity: f.entity,
            attribute: f.attribute.clone(),
            valid_from: f.valid_from,
            valid_to: f.valid_to,
            tx_count: f.tx_count,
            value_bytes: encode_value(&f.value),
            asserted: f.asserted,
        }
    }

    /// Smallest possible key for `entity`: every EAVT key of that entity sorts at or after it.
    pub fn entity_start(entity: EntityId) -> Self {
        EavtKey {
            entity,
            attribute: String::new(),
            valid_from: i64::MIN,
            valid_to: i64::MIN,
            tx_count: 0,
            value_bytes: Vec::new(),
            asserted: false,
        }
    }

    /// Smallest possible key for the `(entity, attribute)` pair.
    pub fn entity_attribute_start(entity: EntityId, attribute: &str) -> Self {
        EavtKey {
            attribute: attribute.to_string(),
            ..EavtKey::entity_start(entity)
        }
    }
}

impl AevtKey {
    pub fn from_fact(f: &Fact) -> Self {
        AevtKey {
            attribute: f.attribute.clone(),
            entity: f.entity,
            valid_from: f.valid_from,
            valid_to: f.valid_to,
            tx_count: f.tx_count,
            value_bytes: encode_value(&f.value),
            asserted: f.asserted,
        }
    }

    /// Smallest possible key for `attribute`.
    pub fn attribute_start(attribute: &str) -> Self {
        AevtKey {
            attribute: attribute.to_string(),
            entity: EntityId::nil(),
            valid_from: i64::MIN,
            valid_to: i64::MIN,
            tx_count: 0,
            value_bytes: Vec::new(),
            asserted: false,
        }
    }
}

// ─── Indexes ─────────────────────────────────────────────────────────────────

/// The pending (uncheckpointed) facts' indexes: each key maps to the fact's
/// position in `FactStorage`'s pending list.
#[derive(Default, Clone)]
pub struct Indexes {
    pub(crate) eavt: std::collections::BTreeMap<EavtKey, usize>,
    pub(crate) aevt: std::collections::BTreeMap<AevtKey, usize>,
}

impl Indexes {
    pub fn new() -> Self {
        Self::default()
    }

    /// EAVT includes both window bounds, transaction count and operation,
    /// so the same search also detects duplicate records during replay.
    pub(crate) fn insert(&mut self, fact: &Fact, pos: usize) -> bool {
        let std::collections::btree_map::Entry::Vacant(slot) =
            self.eavt.entry(EavtKey::from_fact(fact))
        else {
            return false;
        };
        slot.insert(pos);
        self.aevt.insert(AevtKey::from_fact(fact), pos);
        true
    }
}

#[cfg(kani)]
mod verification;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::types::{Fact, VALID_TIME_FOREVER, Value};
    use uuid::Uuid;

    #[test]
    fn set_encoding_keeps_element_boundaries() {
        use crate::graph::types::ValueSet;
        let set = |v: Vec<Value>| encode_value(&Value::Set(ValueSet::new(v).unwrap()));
        let s = |x: &str| Value::String(x.to_string());
        assert_ne!(
            set(vec![s("ab")]),
            set(vec![s("a"), s("b")]),
            "one string vs two"
        );
        assert_ne!(
            set(vec![s("a")]),
            set(vec![s("a"), s("")]),
            "an empty element"
        );
        assert_eq!(
            set(vec![Value::Integer(2), Value::Integer(1)]),
            set(vec![Value::Integer(1), Value::Integer(2)]),
            "order does not matter"
        );
        assert_ne!(
            set(vec![]),
            encode_value(&Value::Null),
            "empty set is not nil"
        );
    }

    fn fact_at(entity: Uuid, attr: &str, value: Value, asserted: bool) -> Fact {
        let mut f = Fact::with_valid_time(
            entity,
            attr.to_string(),
            value,
            100,
            7,
            100,
            VALID_TIME_FOREVER,
        );
        f.asserted = asserted;
        f
    }

    /// #371: two values of one attribute in one transaction must both be indexed,
    /// and an assertion and a retraction of one value must not collide.
    #[test]
    fn same_tx_values_and_assert_retract_keep_distinct_entries() {
        let e = Uuid::from_u128(1);
        let mut idx = Indexes::new();
        idx.insert(
            &fact_at(e, ":kind", Value::Ref(Uuid::from_u128(10)), true),
            0,
        );
        idx.insert(
            &fact_at(e, ":kind", Value::Ref(Uuid::from_u128(11)), true),
            1,
        );
        idx.insert(
            &fact_at(e, ":kind", Value::Ref(Uuid::from_u128(11)), false),
            2,
        );
        assert_eq!(idx.eavt.len(), 3, "EAVT keeps every value and op");
        assert_eq!(idx.aevt.len(), 3, "AEVT keeps every value and op");
    }

    #[test]
    fn entity_and_attribute_start_keys_sort_before_every_matching_key() {
        let e = Uuid::from_u128(5);
        let f = fact_at(e, ":a", Value::Null, false);
        assert!(EavtKey::entity_start(e) <= EavtKey::from_fact(&f));
        assert!(EavtKey::entity_attribute_start(e, ":a") <= EavtKey::from_fact(&f));
        assert!(AevtKey::attribute_start(":a") <= AevtKey::from_fact(&f));
        assert!(EavtKey::entity_start(Uuid::from_u128(6)) > EavtKey::from_fact(&f));
    }

    #[test]
    fn test_encode_value_sort_order() {
        let ints = [i64::MIN, -1, 0, 1, i64::MAX].map(|n| encode_value(&Value::Integer(n)));
        assert!(ints.windows(2).all(|w| w[0] < w[1]), "integers in order");
        let floats = [f64::NEG_INFINITY, -1.0, 0.0, 1.0, f64::INFINITY]
            .map(|f| encode_value(&Value::Float(f)));
        assert!(floats.windows(2).all(|w| w[0] < w[1]), "floats in order");
        let null = encode_value(&Value::Null);
        let b = encode_value(&Value::Boolean(false));
        assert!(null < b, "null before boolean");
        assert!(b < ints[2], "boolean before integer");
        assert_eq!(
            encode_value(&Value::Float(f64::NAN)),
            encode_value(&Value::Float(-f64::NAN)),
            "NaN is canonical"
        );
    }

    /// The NaN position `encode_value`'s doc comment states (#688). The bytes
    /// match v2's v7 index keys, so this pins them as they are rather than as
    /// they should sort.
    #[test]
    fn test_encode_value_nan_sorts_among_negative_subnormals() {
        let nan = encode_value(&Value::Float(f64::NAN));
        assert_eq!(nan, [0x03, 0x7F, 0xF8, 0, 0, 0, 0, 0, 0]);
        let twin = encode_value(&Value::Float(f64::from_bits(0x8007_FFFF_FFFF_FFFF)));
        assert_eq!(nan, twin, "NaN is byte-equal to one negative subnormal");
        let below = encode_value(&Value::Float(f64::from_bits(0x8008_0000_0000_0000)));
        let above = encode_value(&Value::Float(f64::from_bits(0x8007_FFFF_FFFF_FFFE)));
        assert!(below < nan, "NaN sorts after a smaller negative subnormal");
        assert!(nan < above, "NaN sorts before a larger negative subnormal");
        assert!(nan < encode_value(&Value::Float(-0.0)), "NaN < -0.0");
        assert!(
            nan < encode_value(&Value::Float(f64::INFINITY)),
            "NaN < +inf"
        );
    }
}
