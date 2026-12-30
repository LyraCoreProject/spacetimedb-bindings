//! Our derive reads, writes and describes a struct as the derive of SpacetimeDB does, and fails with the same words.

use spacetimedb::sats::serde::SerdeWrapper;
use spacetimedb::sats::{bsatn, de::DeserializeOwned};
use spacetimedb::spacetimedb_lib as lib;
use std::fmt::Debug;

macro_rules! both {
    ($(#[$meta:meta])* struct $name:ident $fields:tt) => {
        pub mod ours {
            #[derive(spacetimedb::SpacetimeType, Debug, Clone, PartialEq)]
            $(#[$meta])*
            pub struct $name $fields
        }
        pub mod theirs {
            use super::lib;
            #[derive(lib::sats::SpacetimeType, Debug, Clone, PartialEq)]
            #[sats(crate = lib)]
            $(#[$meta])*
            pub struct $name $fields
        }
    };
}

mod mixed {
    use super::*;
    both! {
        struct Creature {
            pub id: u32,
            pub level: Option<u8>,
            pub from: String,
            pub spells: Vec<u32>,
        }
    }
}

mod packed {
    use super::*;
    both! {
        #[repr(C)]
        struct Place {
            pub x: f32,
            pub y: f32,
        }
    }
}

mod empty {
    use super::*;
    both! {
        struct Nothing {}
    }
}

fn text<T: Debug, E: Debug + ToString>(read: Result<T, E>) -> Result<String, String> {
    read.map(|value| format!("{value:?}"))
        .map_err(|error| error.to_string())
}

fn same_bytes<A: DeserializeOwned + Debug, B: DeserializeOwned + Debug>(
    bytes: &[u8],
) -> Result<String, String> {
    let read = text(bsatn::from_slice::<A>(bytes));
    assert_eq!(read, text(bsatn::from_slice::<B>(bytes)));
    read
}

fn same_json<A: DeserializeOwned + Debug, B: DeserializeOwned + Debug>(
    json: &str,
) -> Result<String, String> {
    let read = text(serde_json::from_str::<SerdeWrapper<A>>(json).map(|value| value.0));
    assert_eq!(
        read,
        text(serde_json::from_str::<SerdeWrapper<B>>(json).map(|value| value.0))
    );
    read
}

/// Writes and describes a struct with both derives.
macro_rules! same_output {
    ($kind:ident :: $name:ident $value:tt) => {{
        let (ours, theirs) = ($kind::ours::$name $value, $kind::theirs::$name $value);
        assert_eq!(bsatn::to_vec(&ours).unwrap(), bsatn::to_vec(&theirs).unwrap());
        let json = serde_json::to_string(SerdeWrapper::from_ref(&ours)).unwrap();
        assert_eq!(json, serde_json::to_string(SerdeWrapper::from_ref(&theirs)).unwrap());
        assert_eq!(
            lib::resolved_type_via_v9::<$kind::ours::$name>(),
            lib::resolved_type_via_v9::<$kind::theirs::$name>()
        );
        json
    }};
}

#[test]
fn a_struct_has_the_same_bytes_names_and_type() {
    let json = same_output!(mixed::Creature {
        id: 7,
        level: Some(3),
        from: "Durotar".into(),
        spells: vec![1, 2]
    });
    assert_eq!(
        json,
        r#"{"id":7,"level":{"some":3},"from":"Durotar","spells":[1,2]}"#
    );
    same_output!(packed::Place { x: 1.5, y: -2.0 });
    assert_eq!(same_output!(empty::Nothing {}), "{}");
}

#[test]
fn bytes_give_the_same_struct_or_the_same_error() {
    let row = mixed::theirs::Creature {
        id: 7,
        level: Some(3),
        from: "Durotar".into(),
        spells: vec![1, 2],
    };
    let bytes = bsatn::to_vec(&row).unwrap();
    for end in 0..=bytes.len() {
        let read = same_bytes::<mixed::ours::Creature, mixed::theirs::Creature>(&bytes[..end]);
        assert_eq!(read.is_ok(), end == bytes.len());
    }
    for end in 0..=8 {
        let read = same_bytes::<packed::ours::Place, packed::theirs::Place>(&[1; 8][..end]);
        assert_eq!(read.is_ok(), end == 8);
    }
    same_bytes::<empty::ours::Nothing, empty::theirs::Nothing>(&[]).unwrap();
}

#[test]
fn names_give_the_same_struct_or_the_same_error() {
    let ok = [
        r#"{"id":7,"level":{"some":3},"from":"Durotar","spells":[1,2]}"#,
        r#"{"spells":[],"from":"","level":{"none":[]},"id":0}"#,
        r#"[7,{"some":3},"Durotar",[1,2]]"#,
    ];
    for json in ok {
        same_json::<mixed::ours::Creature, mixed::theirs::Creature>(json).unwrap();
    }
    let wrong = [
        ("{}", "missing field `id`"),
        (
            r#"{"id":7,"level":{"none":[]},"spells":[]}"#,
            "missing field `from`",
        ),
        (r#"{"id":7,"id":8}"#, "duplicate field `id`"),
        (r#"{"id":7,"name":"x"}"#, "unknown field `name`"),
        ("[7]", "invalid length 1"),
        ("7", "a Creature tuple"),
        (r#"{"id":"x"}"#, "invalid type"),
    ];
    for (json, words) in wrong {
        let error = same_json::<mixed::ours::Creature, mixed::theirs::Creature>(json).unwrap_err();
        assert!(error.contains(words), "{error}");
    }
    same_json::<empty::ours::Nothing, empty::theirs::Nothing>("{}").unwrap();
    same_json::<empty::ours::Nothing, empty::theirs::Nothing>(r#"{"x":1}"#).unwrap_err();
}
