//! Read CONTRACT.md before implementing either side.
#![no_std]

use core::ffi::c_void;
use core::mem::size_of;

pub const VERSION: u32 = 2;
pub const SYMBOL: &[u8] = b"lyracore_rules\0";
pub type Entry = unsafe extern "C" fn() -> *const Header;
pub type Handle = *mut c_void;
pub type Status = u32;

pub const OK: Status = 0;
pub const USER: Status = 1;
pub const PANIC: Status = 2;
pub const FAILURE: Status = 3;
pub const UNIQUE: Status = 12;
pub const MISSING: Status = 13;
/// A generated column is zero or too large for its table.
pub const OVERFLOW: Status = 14;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Header {
    pub version: u32,
    pub rules_size: u32,
    pub host_size: u32,
}

pub const HEADER: Header = Header {
    version: VERSION,
    rules_size: size_of::<Rules>() as u32,
    host_size: size_of::<Host>() as u32,
};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Slice<T> {
    pub ptr: *const T,
    pub len: usize,
}

impl<T> From<&[T]> for Slice<T> {
    fn from(value: &[T]) -> Self {
        Self {
            ptr: value.as_ptr(),
            len: value.len(),
        }
    }
}

impl<T> Slice<T> {
    /// # Safety
    /// The owner supplies a valid slice for the returned borrow, including at length zero.
    pub unsafe fn get(&self) -> &[T] {
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
}

pub type Bytes = Slice<u8>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Sink {
    pub ctx: Handle,
    pub write: unsafe extern "C" fn(Handle, Bytes) -> Status,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Binding {
    pub name: Bytes,
    pub id: u32,
}

#[repr(C)]
pub struct Open {
    pub identity: [u8; 32],
    pub tables: Slice<Binding>,
    pub indexes: Slice<Binding>,
}

#[repr(C)]
pub struct Call {
    pub reducer: u32,
    pub args: Bytes,
    pub connection: [u8; 16],
    pub claims: Bytes,
    pub host: *const Host,
}

pub const ALL: u32 = 0;
pub const POINT: u32 = 1;
pub const RANGE: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Scan {
    pub table: u32,
    pub index: u32,
    pub kind: u32,
    pub page: u8,
    pub prefix_len: u16,
    pub key: Bytes,
    pub lower: Bytes,
    pub upper: Bytes,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rows {
    pub ctx: Handle,
    pub row: unsafe extern "C" fn(Handle, Bytes, Slice<u16>) -> Status,
}

pub const INSERT: u32 = 1;
pub const UPDATE: u32 = 2;
pub const DELETE: u32 = 3;
pub const CLEAR: u32 = 4;
pub const DELETE_SCAN: u32 = 5;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Edit {
    pub kind: u32,
    pub scan: Scan,
    pub row: Bytes,
}

pub type Read = unsafe extern "C" fn(Handle, Scan, Rows) -> Status;
pub type Write = unsafe extern "C" fn(Handle, Edit, Sink, *mut u64) -> Status;
pub type Count = unsafe extern "C" fn(Handle, u32, *mut u64) -> Status;

#[repr(C)]
pub struct Host {
    pub ctx: Handle,
    pub scan: Read,
    pub edit: Write,
    pub count: Count,
    pub sequence: unsafe extern "C" fn(Handle, u32, u16, *mut [u8; 16]) -> Status,
    pub time: unsafe extern "C" fn(Handle, *mut i64) -> Status,
    pub sender: unsafe extern "C" fn(Handle, *mut [u8; 32]) -> Status,
    pub log: unsafe extern "C" fn(Handle, u8, Bytes) -> Status,
}

pub const ADDED: u32 = 1;
pub const REMOVED: u32 = 2;
pub const EVENT: u32 = 3;

/// What one call did to a live table. The added and removed rows are net. Only zeros say that the rules
/// do not know the numbers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Changed {
    pub table: u32,
    pub rows: u64,
    pub added: u64,
    pub removed: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Changes {
    pub ctx: Handle,
    /// Sets the flag if the Host reads the rows of this table.
    pub table: unsafe extern "C" fn(Handle, Changed, *mut bool) -> Status,
    pub emit: unsafe extern "C" fn(Handle, u32, u32, Bytes) -> Status,
}

#[repr(C)]
pub struct Rules {
    pub header: Header,
    pub describe: unsafe extern "C" fn(Sink) -> Status,
    pub open: unsafe extern "C" fn(*const Open, *mut Handle) -> Status,
    pub call: unsafe extern "C" fn(Handle, *const Call, Sink) -> Status,
    pub prepare: unsafe extern "C" fn(Handle, Changes) -> Status,
    pub finish: unsafe extern "C" fn(Handle) -> Status,
    pub undo: unsafe extern "C" fn(Handle) -> Status,
    pub close: unsafe extern "C" fn(Handle) -> Status,
    pub scan: Read,
    pub edit: Write,
    pub count: Count,
}
