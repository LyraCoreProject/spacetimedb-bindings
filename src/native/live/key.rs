use crate::sats::algebraic_value::ser::value_serialize;
use crate::sats::{
    AlgebraicType, WithTypespace, bsatn,
    de::{DeserializeSeed, WithBound},
};
use crate::{AlgebraicValue as Value, Errno, Serialize};
use smallvec::SmallVec;
use std::ops::Bound::{self, Excluded, Included, Unbounded};

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Key {
    Scalar(Value),
    Numbers([u64; 4]),
    Composite(Box<[Value]>),
}

impl<T: Serialize + ?Sized> From<&T> for Key {
    #[inline]
    fn from(value: &T) -> Self {
        Self::Scalar(value_serialize(value))
    }
}

#[inline]
fn number(value: &Value) -> Option<u64> {
    Some(match *value {
        Value::Bool(x) => x as u64,
        Value::U8(x) => x.into(),
        Value::U16(x) => x.into(),
        Value::U32(x) => x.into(),
        Value::U64(x) => x,
        Value::I8(x) => x.cast_unsigned().wrapping_add(1 << 7).into(),
        Value::I16(x) => x.cast_unsigned().wrapping_add(1 << 15).into(),
        Value::I32(x) => x.cast_unsigned().wrapping_add(1 << 31).into(),
        Value::I64(x) => x.cast_unsigned() ^ (1 << 63),
        _ => return None,
    })
}

impl Key {
    /// The value of a one-column key.
    pub fn scalar(&self) -> &Value {
        let Self::Scalar(value) = self else {
            panic!("expected one column")
        };
        value
    }

    fn into_scalar(self) -> Value {
        let Self::Scalar(value) = self else {
            panic!("expected one column")
        };
        value
    }

    #[inline]
    pub fn number(&self) -> Option<u64> {
        match self {
            Self::Scalar(value) => number(value),
            _ => None,
        }
    }

    #[inline]
    pub fn tuple<const N: usize>(fields: [Self; N]) -> Self {
        Self::combine(fields)
    }

    #[inline]
    fn combine(fields: impl AsRef<[Self]> + IntoIterator<Item = Self>) -> Self {
        let count = fields.as_ref().len();
        if count == 1 {
            return fields.into_iter().next().unwrap();
        }
        if count <= 4 {
            let mut numbers = [0; 4];
            if fields.as_ref().iter().zip(&mut numbers).all(|(key, dst)| {
                key.number().is_some_and(|n| {
                    *dst = n;
                    true
                })
            }) {
                return Self::Numbers(numbers);
            }
        }
        Self::Composite(fields.into_iter().map(Key::into_scalar).collect())
    }

    // Prefix bounds can end before we know the types of the remaining columns.
    pub(super) fn pack(self) -> Self {
        let Self::Composite(values) = self else {
            return self;
        };
        let mut numbers = [0; 4];
        for (i, value) in values.iter().enumerate() {
            numbers[i] = match value {
                Value::Min => 0,
                Value::Max => u64::MAX,
                _ => number(value).expect("numeric index bound"),
            };
        }
        Self::Numbers(numbers)
    }
}

#[derive(Clone, Debug)]
pub enum Query {
    Point(Key),
    Range(Bound<Key>, Bound<Key>),
}

impl Query {
    /// Equality on the leading columns followed by bounds on the next one.
    pub fn range(width: usize, prefix: &[Key], lo: Bound<Key>, hi: Bound<Key>) -> Self {
        assert!(prefix.len() < width);
        if width == 1 {
            return Self::Range(lo, hi);
        }
        let endpoint = |bound: Bound<Key>, upper: bool| {
            if prefix.is_empty() && bound == Unbounded {
                return Unbounded;
            }
            let excluded = matches!(bound, Excluded(_));
            let pad = if upper ^ excluded {
                Value::Max
            } else {
                Value::Min
            };
            let mut values: SmallVec<[Value; 4]> =
                prefix.iter().cloned().map(Key::into_scalar).collect();
            if let Included(v) | Excluded(v) = bound {
                values.push(v.into_scalar());
            }
            values.resize(width, pad);
            let key = Key::Composite(values.into_boxed_slice());
            if excluded {
                Excluded(key)
            } else {
                Included(key)
            }
        };
        Self::Range(endpoint(lo, false), endpoint(hi, true))
    }
}

fn fields(types: &[AlgebraicType], mut bytes: &[u8]) -> Result<Vec<Key>, Errno> {
    let mut keys = Vec::with_capacity(types.len());
    for ty in types {
        let v = bsatn::decode(ty, &mut bytes).map_err(|_| Errno::BSATN_DECODE_ERROR)?;
        keys.push(Key::Scalar(v));
    }
    if !bytes.is_empty() {
        return Err(Errno::BSATN_DECODE_ERROR);
    }
    Ok(keys)
}

/// Reads up to four integer columns without a decoder. Most index keys are of this kind.
fn integers(types: &[AlgebraicType], mut bytes: &[u8]) -> Option<Key> {
    let mut take = |ty: &AlgebraicType| {
        macro_rules! value {
            ($variant:ident, $ty:ty) => {{
                let (head, rest) = bytes.split_first_chunk()?;
                bytes = rest;
                Value::$variant(<$ty>::from_le_bytes(*head))
            }};
        }
        Some(match ty {
            AlgebraicType::U8 => value!(U8, u8),
            AlgebraicType::U16 => value!(U16, u16),
            AlgebraicType::U32 => value!(U32, u32),
            AlgebraicType::U64 => value!(U64, u64),
            AlgebraicType::I8 => value!(I8, i8),
            AlgebraicType::I16 => value!(I16, i16),
            AlgebraicType::I32 => value!(I32, i32),
            AlgebraicType::I64 => value!(I64, i64),
            _ => return None,
        })
    };
    let key = match types {
        [ty] => Key::Scalar(take(ty)?),
        _ if types.len() > 4 => return None,
        _ => {
            let mut numbers = [0; 4];
            for (ty, dst) in types.iter().zip(&mut numbers) {
                *dst = number(&take(ty)?)?;
            }
            Key::Numbers(numbers)
        }
    };
    bytes.is_empty().then_some(key)
}

impl Query {
    /// The caller supplies resolved column types in index order.
    pub fn point_bsatn(types: &[AlgebraicType], bytes: &[u8]) -> Result<Self, Errno> {
        if types.is_empty() {
            return Err(Errno::BSATN_DECODE_ERROR);
        }
        if let Some(key) = integers(types, bytes) {
            return Ok(Self::Point(key));
        }
        Ok(Self::Point(Key::combine(fields(types, bytes)?)))
    }

    pub fn range_bsatn(
        types: &[AlgebraicType],
        prefix_len: usize,
        prefix: &[u8],
        lo: &[u8],
        hi: &[u8],
    ) -> Result<Self, Errno> {
        let ty = types.get(prefix_len).ok_or(Errno::BSATN_DECODE_ERROR)?;
        let prefix = fields(&types[..prefix_len], prefix)?;
        let bound = |mut bytes: &[u8]| {
            let value = WithBound(WithTypespace::empty(ty))
                .deserialize(bsatn::Deserializer::new(&mut bytes))
                .map_err(|_| Errno::BSATN_DECODE_ERROR)?;
            if !bytes.is_empty() {
                return Err(Errno::BSATN_DECODE_ERROR);
            }
            Ok::<_, Errno>(value.map(Key::Scalar))
        };
        Ok(Self::range(types.len(), &prefix, bound(lo)?, bound(hi)?))
    }
}
