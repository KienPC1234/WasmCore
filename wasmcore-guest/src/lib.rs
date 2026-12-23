//! Lightweight helper crate for Rust WebAssembly guests targeting WasmCore.
//!
//! Provides zero-dependency helpers for WasmCore's byte-buffer ABI:
//!
//! * `wasmcore_alloc(len: i32) -> i32`
//! * `wasmcore_dealloc(ptr: i32, len: i32)`
//! * `(ptr: i32, len: i32) -> i64` packed output descriptor `((ptr as u32 as u64) << 32) | (len as u32 as u64)`
//!
//! # Example
//!
//! ```ignore
//! use wasmcore_guest::{export_allocator, export_bytes};
//!
//! export_allocator!();
//!
//! export_bytes!(echo => |input: &[u8]| input.to_vec());
//! ```

use core::cell::RefCell;

thread_local! {
    static OUTPUT_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Packs a `(ptr, len)` byte region descriptor into the `i64` format expected by
/// `WasmModule.callBytes`.
#[inline]
pub fn pack(ptr: *const u8, len: usize) -> i64 {
    let ptr_u64 = ptr as u32 as u64;
    let len_u64 = len as u32 as u64;
    ((ptr_u64 << 32) | len_u64) as i64
}

/// Packs a byte slice into the `i64` descriptor expected by `WasmModule.callBytes`.
#[inline]
pub fn pack_slice(bytes: &[u8]) -> i64 {
    pack(bytes.as_ptr(), bytes.len())
}

/// Unpacks an `i64` descriptor produced by [`pack`] into `(ptr, len)`.
#[inline]
pub fn unpack(packed: i64) -> (u32, u32) {
    let bits = packed as u64;
    ((bits >> 32) as u32, (bits & 0xFFFF_FFFF) as u32)
}

/// Converts a host-supplied `(ptr, len)` pair into a borrowed byte slice.
///
/// Returns an empty slice when `len <= 0`.
///
/// # Safety
///
/// The caller must guarantee that `ptr..ptr + len` is valid for reads for the
/// lifetime `'a` and lies inside the guest's linear memory. WasmCore's host
/// side enforces this for every `callBytes` invocation.
#[inline]
pub unsafe fn input_slice<'a>(ptr: i32, len: i32) -> &'a [u8] {
    if len <= 0 {
        &[]
    } else {
        // SAFETY: guaranteed by the caller / WasmCore host ABI.
        unsafe { core::slice::from_raw_parts(ptr as u32 as *const u8, len as usize) }
    }
}

/// Stores `bytes` in a module-owned output buffer and returns its packed `(ptr, len)`
/// descriptor.
///
/// The buffer stays valid until the next call to `store_output`, matching WasmCore's
/// `callBytes` contract without leaking memory across calls.
pub fn store_output(bytes: Vec<u8>) -> i64 {
    OUTPUT_BUFFER.with(|cell| {
        let mut output = cell.borrow_mut();
        *output = bytes;
        pack_slice(&output)
    })
}

/// Wraps a `fn(&[u8]) -> Vec<u8>` handler into WasmCore's `(i32, i32) -> i64` ABI.
///
/// # Safety
///
/// Must only be called with a valid `(ptr, len)` region in linear memory (as supplied
/// by WasmCore's `callBytes`).
#[inline]
pub unsafe fn handle_bytes(ptr: i32, len: i32, handler: impl FnOnce(&[u8]) -> Vec<u8>) -> i64 {
    // SAFETY: forwarded from caller.
    let input = unsafe { input_slice(ptr, len) };
    let output = handler(input);
    store_output(output)
}

/// Allocates `len` bytes in guest linear memory for the host to write into.
#[inline]
pub fn alloc(len: i32) -> i32 {
    if len <= 0 {
        return 0;
    }
    let mut buffer = Vec::<u8>::with_capacity(len as usize);
    let ptr = buffer.as_mut_ptr();
    core::mem::forget(buffer);
    ptr as u32 as i32
}

/// Releases memory previously allocated by [`alloc`] with the same `len`.
///
/// # Safety
///
/// `ptr` and `len` must match a previous allocation returned by [`alloc`] that has not
/// already been deallocated.
#[inline]
pub unsafe fn dealloc(ptr: i32, len: i32) {
    if ptr == 0 || len <= 0 {
        return;
    }
    let cap = len as usize;
    // SAFETY: caller guarantees `ptr` was allocated by `alloc(len)`.
    unsafe {
        drop(Vec::from_raw_parts(ptr as u32 as *mut u8, 0, cap));
    }
}

/// Exports standard `wasmcore_alloc(i32) -> i32` and `wasmcore_dealloc(i32, i32)`
/// symbols required by WasmCore's `callBytes` ABI.
#[macro_export]
macro_rules! export_allocator {
    () => {
        #[unsafe(no_mangle)]
        pub extern "C" fn wasmcore_alloc(len: i32) -> i32 {
            $crate::alloc(len)
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn wasmcore_dealloc(ptr: i32, len: i32) {
            unsafe { $crate::dealloc(ptr, len) }
        }
    };
}

/// Exports a function using WasmCore's `(ptr: i32, len: i32) -> i64` byte-buffer ABI.
///
/// Example:
/// ```ignore
/// wasmcore_guest::export_bytes!(bytes_xor => |input: &[u8]| {
///     input.iter().map(|b| b ^ 0xAA).collect()
/// });
/// ```
#[macro_export]
macro_rules! export_bytes {
    ($name:ident => $handler:expr) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(ptr: i32, len: i32) -> i64 {
            unsafe { $crate::handle_bytes(ptr, len, $handler) }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_unpack_roundtrip() {
        let data = b"wasmcore";
        let packed = pack_slice(data);
        let (ptr, len) = unpack(packed);
        assert_eq!(ptr, data.as_ptr() as u32);
        assert_eq!(len, data.len() as u32);
    }

    #[test]
    fn store_output_replaces_buffer() {
        let _packed1 = store_output(b"hello".to_vec());
        OUTPUT_BUFFER.with(|cell| {
            assert_eq!(cell.borrow().as_slice(), b"hello");
        });
        let packed2 = store_output(b"world!".to_vec());
        let (_ptr, len) = unpack(packed2);
        assert_eq!(len, 6);
        OUTPUT_BUFFER.with(|cell| {
            assert_eq!(cell.borrow().as_slice(), b"world!");
        });
    }

    #[test]
    fn alloc_and_dealloc_handle_non_positive() {
        assert_eq!(alloc(0), 0);
        assert_eq!(alloc(-5), 0);
        unsafe { dealloc(0, 0) };
    }

    #[cfg(target_arch = "wasm32")]
    #[test]
    fn alloc_dealloc_and_handle_bytes_roundtrip_on_wasm32() {
        let ptr = alloc(3);
        assert_ne!(ptr, 0);
        unsafe {
            core::ptr::copy_nonoverlapping(b"abc".as_ptr(), ptr as u32 as *mut u8, 3);
            let packed = handle_bytes(ptr, 3, |bytes| {
                bytes.iter().map(|b| b.to_ascii_uppercase()).collect()
            });
            let (out_ptr, out_len) = unpack(packed);
            assert_eq!(out_len, 3);
            let out = core::slice::from_raw_parts(out_ptr as *const u8, out_len as usize);
            assert_eq!(out, b"ABC");
            dealloc(ptr, 3);
        }
    }
}
