#[spacetimedb::table(accessor = too_many)]
pub struct TooMany {
    #[primary_key]
    id: u32,
    #[index(btree)]
    c1: u32,
    #[index(btree)]
    c2: u32,
    #[index(btree)]
    c3: u32,
    #[index(btree)]
    c4: u32,
    #[index(btree)]
    c5: u32,
    #[index(btree)]
    c6: u32,
    #[index(btree)]
    c7: u32,
    #[index(btree)]
    c8: u32,
    #[index(btree)]
    c9: u32,
    #[index(btree)]
    c10: u32,
    #[index(btree)]
    c11: u32,
    #[index(btree)]
    c12: u32,
    #[index(btree)]
    c13: u32,
    #[index(btree)]
    c14: u32,
    #[index(btree)]
    c15: u32,
    #[index(btree)]
    c16: u32,
    #[index(btree)]
    c17: u32,
    #[index(btree)]
    c18: u32,
    #[index(btree)]
    c19: u32,
    #[index(btree)]
    c20: u32,
    #[index(btree)]
    c21: u32,
    #[index(btree)]
    c22: u32,
    #[index(btree)]
    c23: u32,
    #[index(btree)]
    c24: u32,
    #[index(btree)]
    c25: u32,
    #[index(btree)]
    c26: u32,
    #[index(btree)]
    c27: u32,
    #[index(btree)]
    c28: u32,
    #[index(btree)]
    c29: u32,
    #[index(btree)]
    c30: u32,
    #[index(btree)]
    c31: u32,
    #[index(btree)]
    c32: u32,
}

fn main() {}
