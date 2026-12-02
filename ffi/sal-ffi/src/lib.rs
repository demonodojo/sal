//! Values of a sal program as Rust sees them across an `extern fn` (SPEC «Enlace con Rust»).
//!
//! A sal `extern fn` is a Rust function exported with `#[no_mangle] pub extern "C" fn`. Its
//! parameters and result use these types:
//!
//! | sal | Rust |
//! |-----|------|
//! | `Int`, `Float`, `Bool`, `Unit` | `i64`, `f64`, `bool`, `()` |
//! | `String` | [`SalString`] (owned: moved in, or returned) |
//! | `&String` | [`SalStr`] (borrowed for the call) |
//! | `Bytes` | [`SalBytes`] (owned) |
//! | `&Bytes` / `&mut Bytes` | [`SalBytesRef`] / [`SalBytesMut`] (borrowed for the call) |
//!
//! Every owned block is allocated and freed by the sal runtime, never by Rust's allocator:
//! [`SalString::new`] and [`SalBytes::new`] ask the runtime for it, and `Drop` gives it back.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;

extern "C" {
    fn sal_ffi_str_new(p: *const u8, len: i64) -> *mut u8;
    fn sal_ffi_bytes_new(len: i64) -> *mut c_void;
    fn sal_free(p: *mut c_void);
    fn sal_bytes_free(b: *mut c_void);
    fn sal_bytes_len(b: *mut c_void) -> i64;
    fn sal_bytes_ptr(b: *mut c_void) -> i64;
}

/// Bytes of a sal `String` at `p`: the length is the i64 just before them.
///
/// # Safety
/// `p` points at the bytes of a live sal `String`.
unsafe fn str_bytes<'a>(p: NonNull<u8>) -> &'a [u8] {
    let len = *(p.as_ptr().sub(8) as *const i64);
    std::slice::from_raw_parts(p.as_ptr(), len as usize)
}

/// A sal `String` owned by Rust. Dropping it frees the block with the sal runtime.
#[repr(transparent)]
pub struct SalString(NonNull<u8>);

impl SalString {
    /// A new sal `String` with a copy of `s`.
    pub fn new(s: &str) -> SalString {
        SalString::from_bytes(s.as_bytes())
    }

    /// A new sal `String` with a copy of `b` (sal strings are bytes; they need not be UTF-8).
    pub fn from_bytes(b: &[u8]) -> SalString {
        let p = unsafe { sal_ffi_str_new(b.as_ptr(), b.len() as i64) };
        SalString(NonNull::new(p).expect("sal_ffi_str_new returned null"))
    }

    pub fn as_bytes(&self) -> &[u8] {
        unsafe { str_bytes(self.0) }
    }

    pub fn to_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.as_bytes())
    }

    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrow it as a `&String` argument would arrive.
    pub fn as_sal_str(&self) -> SalStr<'_> {
        SalStr(self.0, PhantomData)
    }
}

impl Drop for SalString {
    fn drop(&mut self) {
        unsafe { sal_free(self.0.as_ptr() as *mut c_void) }
    }
}

impl std::fmt::Debug for SalString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self.as_bytes()))
    }
}

// The runtime's allocator is thread-safe and a `String` has one owner.
unsafe impl Send for SalString {}

/// A sal `&String`: borrowed for the call. It cannot be kept after the call returns.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct SalStr<'a>(NonNull<u8>, PhantomData<&'a [u8]>);

impl<'a> SalStr<'a> {
    pub fn as_bytes(&self) -> &'a [u8] {
        unsafe { str_bytes(self.0) }
    }

    pub fn to_str(&self) -> Result<&'a str, std::str::Utf8Error> {
        std::str::from_utf8(self.as_bytes())
    }

    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::fmt::Debug for SalStr<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self.as_bytes()))
    }
}

fn bytes_slice<'a>(b: NonNull<c_void>) -> &'a [u8] {
    unsafe {
        let len = sal_bytes_len(b.as_ptr()) as usize;
        let p = sal_bytes_ptr(b.as_ptr()) as *const u8;
        if len == 0 || p.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(p, len)
        }
    }
}

fn bytes_slice_mut<'a>(b: NonNull<c_void>) -> &'a mut [u8] {
    unsafe {
        let len = sal_bytes_len(b.as_ptr()) as usize;
        let p = sal_bytes_ptr(b.as_ptr()) as *mut u8;
        if len == 0 || p.is_null() {
            &mut []
        } else {
            std::slice::from_raw_parts_mut(p, len)
        }
    }
}

/// A sal `Bytes` owned by Rust. Dropping it frees the block with the sal runtime.
#[repr(transparent)]
pub struct SalBytes(NonNull<c_void>);

impl SalBytes {
    /// A new zero-filled sal `Bytes` of `len` bytes.
    pub fn new(len: usize) -> SalBytes {
        let p = unsafe { sal_ffi_bytes_new(len as i64) };
        SalBytes(NonNull::new(p).expect("sal_ffi_bytes_new returned null"))
    }

    /// A new sal `Bytes` with a copy of `b`.
    pub fn from_slice(b: &[u8]) -> SalBytes {
        let mut out = SalBytes::new(b.len());
        out.as_mut_slice().copy_from_slice(b);
        out
    }

    pub fn as_slice(&self) -> &[u8] {
        bytes_slice(self.0)
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        bytes_slice_mut(self.0)
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for SalBytes {
    fn drop(&mut self) {
        unsafe { sal_bytes_free(self.0.as_ptr()) }
    }
}

unsafe impl Send for SalBytes {}

/// A sal `&Bytes`: borrowed for the call.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct SalBytesRef<'a>(NonNull<c_void>, PhantomData<&'a [u8]>);

impl<'a> SalBytesRef<'a> {
    pub fn as_slice(&self) -> &'a [u8] {
        bytes_slice(self.0)
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A sal `&mut Bytes`: borrowed exclusively for the call; writes are seen by the caller.
#[repr(transparent)]
pub struct SalBytesMut<'a>(NonNull<c_void>, PhantomData<&'a mut [u8]>);

impl<'a> SalBytesMut<'a> {
    pub fn as_slice(&self) -> &[u8] {
        bytes_slice(self.0)
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        bytes_slice_mut(self.0)
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
