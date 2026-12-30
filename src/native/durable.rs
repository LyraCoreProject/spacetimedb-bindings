use super::{Context, abi, catch, check};
use std::ptr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Table(pub u32);

pub enum Row<'a> {
    Page { bytes: &'a [u8], offsets: &'a [u16] },
    Bsatn(&'a [u8]),
}

#[derive(Clone, Copy)]
pub enum Scan<'a> {
    All,
    Point {
        index: u32,
        key: &'a [u8],
    },
    Range {
        index: u32,
        prefix: &'a [u8],
        columns: u16,
        lower: &'a [u8],
        upper: &'a [u8],
    },
}

impl Scan<'_> {
    fn request(self, Table(table): Table) -> abi::Scan {
        let empty = [].as_slice().into();
        let all = abi::Scan {
            table,
            kind: abi::ALL,
            index: 0,
            key: empty,
            page: 0,
            prefix_len: 0,
            lower: empty,
            upper: empty,
        };
        match self {
            Self::All => all,
            Self::Point { index, key } => abi::Scan {
                kind: abi::POINT,
                index,
                key: key.into(),
                ..all
            },
            Self::Range {
                index,
                prefix,
                columns,
                lower,
                upper,
            } => abi::Scan {
                kind: abi::RANGE,
                index,
                key: prefix.into(),
                prefix_len: columns,
                lower: lower.into(),
                upper: upper.into(),
                ..all
            },
        }
    }
}

impl Context<'_> {
    pub fn count(&self, table: Table) -> Result<u64, abi::Status> {
        let mut count = 0;
        check(unsafe { (self.host.count)(self.host.ctx, table.0, &mut count) })?;
        Ok(count)
    }

    pub fn scan<T, F>(
        &self,
        table: Table,
        scan: Scan<'_>,
        page: bool,
        decode: F,
    ) -> Result<Vec<T>, abi::Status>
    where
        F: Fn(Row<'_>) -> Result<T, abi::Status>,
    {
        let mut rows = Vec::new();
        self.visit_rows(table, scan, page, |row| {
            rows.push(decode(row)?);
            Ok(())
        })?;
        Ok(rows)
    }

    pub(super) fn visit_rows<F>(
        &self,
        table: Table,
        scan: Scan<'_>,
        page: bool,
        mut consume: F,
    ) -> Result<(), abi::Status>
    where
        F: FnMut(Row<'_>) -> Result<(), abi::Status>,
    {
        unsafe extern "C" fn visit<F: FnMut(Row<'_>) -> Result<(), abi::Status>>(
            ctx: abi::Handle,
            row: abi::Bytes,
            offsets: abi::Slice<u16>,
        ) -> abi::Status {
            catch(|| {
                let consume = unsafe { &mut *ctx.cast::<F>() };
                let bytes = unsafe { row.get() };
                let row = if offsets.len == 0 {
                    Row::Bsatn(bytes)
                } else {
                    Row::Page {
                        bytes,
                        offsets: unsafe { offsets.get() },
                    }
                };
                consume(row).map_or_else(|status| status, |()| abi::OK)
            })
        }
        let mut request = scan.request(table);
        request.page = page.into();
        let rows = abi::Rows {
            ctx: ptr::from_mut(&mut consume).cast(),
            row: visit::<F>,
        };
        check(unsafe { (self.host.scan)(self.host.ctx, request, rows) })
    }

    pub fn edit(
        &self,
        table: Table,
        kind: u32,
        scan: Scan<'_>,
        row: &[u8],
    ) -> Result<(u64, Vec<u8>), abi::Status> {
        unsafe extern "C" fn generated(ctx: abi::Handle, bytes: abi::Bytes) -> abi::Status {
            catch(|| {
                let out = unsafe { &mut *ctx.cast::<Vec<u8>>() };
                out.extend_from_slice(unsafe { bytes.get() });
                abi::OK
            })
        }
        let mut bytes = Vec::new();
        let mut count = 0;
        let edit = abi::Edit {
            kind,
            scan: scan.request(table),
            row: row.into(),
        };
        let sink = abi::Sink {
            ctx: ptr::from_mut(&mut bytes).cast(),
            write: generated,
        };
        check(unsafe { (self.host.edit)(self.host.ctx, edit, sink, &mut count) })?;
        Ok((count, bytes))
    }
}
