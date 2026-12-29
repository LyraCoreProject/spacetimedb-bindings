use std::hint::black_box;
use std::io::{BufRead, Write};
use std::time::Instant;
const ROWS: u64 = 65536;
const BATCH: u64 = 128;

#[cfg(not(feature = "fast"))]
mod fixture;
#[cfg(not(feature = "fast"))]
use fixture::{Row, Rows, explicit};

#[cfg(feature = "fast")]
#[spacetimedb::table(accessor = sample, index(accessor = position, btree(columns = [area, cell])), index(accessor = by_area, btree(columns = [area])))]
#[derive(Clone)]
pub struct Row {
    #[primary_key]
    pub guid: u64,
    #[unique]
    pub alias: u32,
    pub area: u8,
    pub cell: i32,
    pub payload: u64,
}

fn row(id: u64, payload: u64) -> Row {
    Row {
        guid: id | (1 << 61),
        alias: id as u32,
        area: (id >> 3) as u8,
        cell: (id >> 11) as i32,
        payload,
    }
}

#[derive(Clone, Copy)]
enum Op {
    Lookup,
    Scan,
    Update,
    Undo,
}

#[cfg(feature = "fast")]
mod backend {
    use super::*;
    use spacetimedb::{Local, offline};

    pub struct Bench(sample__TableHandle);

    impl Bench {
        pub fn new() -> Self {
            offline::mount::<sample__TableHandle>();
            let table = Local::__host().sample();
            offline::begin(false);
            for i in 0..ROWS {
                offline::insert::<sample__TableHandle>(row(i, i)).unwrap();
            }
            offline::finish(true);
            Self(table)
        }

        pub fn run(&mut self, op: Op, r: Row) -> u64 {
            match op {
                Op::Lookup => self.0.guid().shared(r.guid).unwrap().payload,
                Op::Scan => self
                    .0
                    .position()
                    .filter_shared((r.area, r.cell))
                    .map(|r| r.payload)
                    .sum(),
                Op::Update | Op::Undo => {
                    offline::begin(false);
                    let value = self.0.guid().update(r).payload;
                    offline::finish(matches!(op, Op::Update));
                    value
                }
            }
        }
    }
}

#[cfg(not(feature = "fast"))]
mod backend {
    use super::*;
    use spacetimedb::native::live::{Key, Query, Store};

    pub struct Bench(Store);

    impl Bench {
        pub fn new() -> Self {
            let mut store = Store::default();
            store.mount::<Rows>(0);
            let mut rows = store.table_mut::<Rows>(0);
            for i in 0..ROWS {
                rows.insert(row(i, i), &mut explicit).unwrap();
            }
            store.finish();
            Self(store)
        }

        pub fn run(&mut self, op: Op, r: Row) -> u64 {
            match op {
                Op::Lookup => {
                    self.0
                        .table::<Rows>(0)
                        .find(0, &Key::from(&r.guid))
                        .unwrap()
                        .unwrap()
                        .payload
                }
                Op::Scan => {
                    let key = Key::tuple([Key::from(&r.area), Key::from(&r.cell)]);
                    self.0
                        .table::<Rows>(0)
                        .scan(2, Query::Point(key))
                        .unwrap()
                        .map(|r| r.payload)
                        .sum()
                }
                Op::Update | Op::Undo => {
                    let value = self
                        .0
                        .table_mut::<Rows>(0)
                        .update(0, r, &mut explicit)
                        .unwrap()
                        .payload;
                    if matches!(op, Op::Update) {
                        self.0.finish()
                    } else {
                        self.0.undo()
                    }
                    value
                }
            }
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let op = match args.next().unwrap().as_str() {
        "lookup" => Op::Lookup,
        "scan" => Op::Scan,
        "update" => Op::Update,
        "undo" => Op::Undo,
        _ => panic!("unknown operation"),
    };
    let pressure = args.next().unwrap() == "pressure";
    let batches: u64 = args.next().unwrap().parse().unwrap();
    let mut perf = args.next().map(|control| {
        let cmd = std::fs::OpenOptions::new()
            .write(true)
            .open(control)
            .unwrap();
        let ack = std::io::BufReader::new(std::fs::File::open(args.next().unwrap()).unwrap());
        (cmd, ack)
    });
    let mut count = |enabled| {
        if let Some((cmd, ack)) = &mut perf {
            cmd.write_all(if enabled { b"enable\n" } else { b"disable\n" })
                .unwrap();
            let mut line = String::new();
            ack.read_line(&mut line).unwrap();
            assert_eq!(line.trim_start_matches('\0').trim(), "ack");
        }
    };
    let evict = vec![1u64; 32 * 1024 * 1024 / 8];
    let mut bench = backend::Bench::new();
    let mut state = 0x97531u64;
    let mut sum = 0u64;
    let mut elapsed = std::time::Duration::ZERO;
    for i in 0..batches + 32 {
        if pressure {
            let total = black_box(&evict).iter().step_by(8).copied().sum::<u64>();
            black_box(total);
        }
        if i >= 32 {
            count(true);
        }
        let start = Instant::now();
        for j in 0..BATCH {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let value = bench.run(op, black_box(row((state >> 32) % ROWS, i * BATCH + j)));
            sum = sum.rotate_left(7).wrapping_add(value);
        }
        if i >= 32 {
            elapsed += start.elapsed();
            count(false);
        }
    }
    if matches!(op, Op::Update | Op::Undo) {
        let last = (state >> 32) % ROWS;
        let expected = if matches!(op, Op::Update) {
            (batches + 32) * BATCH - 1
        } else {
            last
        };
        assert_eq!(bench.run(Op::Lookup, row(last, 0)), expected);
    }
    println!(
        "{} ops, {:.2} ns/op, checksum {sum}",
        batches * BATCH,
        elapsed.as_nanos() as f64 / (batches * BATCH) as f64
    );
}
