//! Reads and describes the structs of a derive. The derive only lists the fields.

use spacetimedb_lib::de::{
    Deserialize, Deserializer, Error, FieldNameVisitor, NamedProductAccess, ProductVisitor,
    SeqProductAccess,
};
use spacetimedb_lib::sats::{AlgebraicType, ProductType, ProductTypeElement};
use std::marker::PhantomData;

/// The type of a struct with these fields.
pub fn product<S>(
    types: &mut S,
    fields: &[(&'static str, fn(&mut S) -> AlgebraicType)],
) -> AlgebraicType {
    let fields = fields
        .iter()
        .map(|(name, make)| ProductTypeElement::new_named(make(types), *name));
    ProductType::new(fields.collect()).into()
}

/// What the derive writes for one struct. A field has the index of its name in `NAMES`.
pub trait Fields<'de>: Sized {
    const NAME: &'static str;
    const NAMES: &'static [&'static str];

    fn in_order<A: SeqProductAccess<'de>>(from: InOrder<A>) -> Result<Self, A::Error>;
    fn by_name<A: NamedProductAccess<'de>>(from: ByName<A>) -> Result<Self, A::Error>;
}

#[inline]
pub fn deserialize<'de, T: Fields<'de>, D: Deserializer<'de>>(from: D) -> Result<T, D::Error> {
    from.deserialize_product(Visitor::<T>(PhantomData))
}

struct Visitor<T>(PhantomData<fn() -> T>);

impl<'de, T: Fields<'de>> ProductVisitor<'de> for Visitor<T> {
    type Output = T;

    fn product_name(&self) -> Option<&str> {
        Some(T::NAME)
    }

    fn product_len(&self) -> usize {
        T::NAMES.len()
    }

    #[inline]
    fn visit_seq_product<A: SeqProductAccess<'de>>(self, from: A) -> Result<T, A::Error> {
        T::in_order(InOrder {
            from,
            shape: Shape::of::<T>(),
        })
    }

    fn visit_named_product<A: NamedProductAccess<'de>>(self, from: A) -> Result<T, A::Error> {
        T::by_name(ByName {
            from,
            shape: Shape::of::<T>(),
            index: 0,
        })
    }
}

/// The name and the fields of a struct, without its type, so that errors need no copy per struct.
#[derive(Clone, Copy)]
struct Shape {
    name: &'static str,
    names: &'static [&'static str],
}

impl Shape {
    fn of<'de, T: Fields<'de>>() -> Self {
        Self {
            name: T::NAME,
            names: T::NAMES,
        }
    }
}

impl<'de> ProductVisitor<'de> for Shape {
    type Output = ();

    fn product_name(&self) -> Option<&str> {
        Some(self.name)
    }

    fn product_len(&self) -> usize {
        self.names.len()
    }

    fn visit_seq_product<A: SeqProductAccess<'de>>(self, _: A) -> Result<(), A::Error> {
        unreachable!("a shape only names the struct in an error")
    }

    fn visit_named_product<A: NamedProductAccess<'de>>(self, _: A) -> Result<(), A::Error> {
        unreachable!("a shape only names the struct in an error")
    }
}

impl<'de> FieldNameVisitor<'de> for Shape {
    type Output = usize;

    fn field_names(&self) -> impl '_ + Iterator<Item = Option<&str>> {
        self.names.iter().copied().map(Some)
    }

    fn visit<E: Error>(self, name: &str) -> Result<usize, E> {
        let index = self.names.iter().position(|known| *known == name);
        index.ok_or_else(|| E::unknown_field_name(name, &self))
    }

    fn visit_seq(self, index: usize) -> usize {
        assert!(index < self.names.len());
        index
    }
}

/// The fields of a struct come in the order of its declaration.
pub struct InOrder<A> {
    from: A,
    shape: Shape,
}

impl<A> InOrder<A> {
    #[inline]
    pub fn next<'de, T: Deserialize<'de>>(&mut self, index: usize) -> Result<T, A::Error>
    where
        A: SeqProductAccess<'de>,
    {
        match self.from.next_element()? {
            Some(value) => Ok(value),
            None => Err(A::Error::invalid_product_length(index, &self.shape)),
        }
    }
}

/// The fields of a struct come with their names, in any order.
pub struct ByName<A> {
    from: A,
    shape: Shape,
    index: usize,
}

impl<A> ByName<A> {
    pub fn next<'de>(&mut self) -> Result<Option<usize>, A::Error>
    where
        A: NamedProductAccess<'de>,
    {
        let index = self.from.get_field_ident(self.shape)?;
        self.index = index.unwrap_or(self.index);
        Ok(index)
    }

    pub fn put<'de, T: Deserialize<'de>>(&mut self, slot: &mut Option<T>) -> Result<(), A::Error>
    where
        A: NamedProductAccess<'de>,
    {
        if slot.is_some() {
            return Err(A::Error::duplicate_field(
                self.index,
                Some(self.shape.names[self.index]),
                &self.shape,
            ));
        }
        *slot = Some(self.from.get_field_value()?);
        Ok(())
    }

    pub fn take<'de, T>(&self, index: usize, slot: Option<T>) -> Result<T, A::Error>
    where
        A: NamedProductAccess<'de>,
    {
        slot.ok_or_else(|| {
            A::Error::missing_field(index, Some(self.shape.names[index]), &self.shape)
        })
    }
}
