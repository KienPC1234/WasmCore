//! Example WebAssembly module used by WasmCore's integration tests.
//!
//! Build variants:
//!
//! * default (`v1`): `add(10, 32) == 42`, `bytes_xor` XORs with `0xAA`.
//! * `--features v2`: `add(10, 32) == 43`, `bytes_xor` XORs with `0x55`.
//!
//! The two variants exist so tests can hot-reload a loaded module with a different
//! `.wasm` binary and observe the behaviour change.
//!
//! # Exported ABI
//!
//! * `add(i32, i32) -> i32`, `trap_div(i32, i32) -> i32`,
//!   `trap_unreachable(i32, i32) -> i32`, `spin_forever(i32, i32) -> i32`
//!   – `callInt` surface.
//! * `wasmcore_alloc(i32) -> i32` and `bytes_xor(i32, i32) -> i64` – `callBytes`
//!   surface. `bytes_xor` XORs the input with a fixed key into a module-owned buffer
//!   and returns `(ptr << 32) | len` pointing at the result.
//! * `memory` is exported automatically by the `cdylib` crate type.

use core::cell::RefCell;
use core::hint::black_box;

/// Key used by `bytes_xor`; differs between the `v1` and `v2` builds.
const XOR_KEY: u8 = if cfg!(feature = "v2") { 0x55 } else { 0xAA };

// The latest output buffer, owned by the module. It is replaced on each `bytes_xor`
// call, so the returned pointer is valid until the next call, which is exactly what
// WasmCore's byte-buffer ABI promises.
thread_local! {
    static OUTPUT_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Adds two integers. `v2` adds one extra so hot-reload is observable.
#[unsafe(no_mangle)]
pub extern "C" fn add(a: i32, b: i32) -> i32 {
    if cfg!(feature = "v2") {
        a.wrapping_add(b).wrapping_add(1)
    } else {
        a.wrapping_add(b)
    }
}

/// Integer division that always traps when `b == 0` (or on `i32::MIN / -1`).
///
/// Rust's checked `/` operator panics before the wasm `i32.div_s` instruction sees the
/// zero divisor. Because this crate is built with `panic = "abort"`, the panic surfaces
/// as a wasm `unreachable` trap rather than "integer divide by zero". A raw
/// `i32.div_s` divide-by-zero trap is covered by a WAT fixture in the Java integration
/// tests.
#[unsafe(no_mangle)]
pub extern "C" fn trap_div(a: i32, b: i32) -> i32 {
    a / b
}

/// Executes the `unreachable` instruction, which always traps.
#[unsafe(no_mangle)]
pub extern "C" fn trap_unreachable(_a: i32, _b: i32) -> i32 {
    core::arch::wasm32::unreachable()
}

/// Loops forever. Wasmtime's fuel metering turns this into a catchable trap.
#[unsafe(no_mangle)]
pub extern "C" fn spin_forever(_a: i32, _b: i32) -> i32 {
    loop {
        // `black_box` keeps the loop alive through optimization.
        black_box(0u32);
    }
}

/// Reserves `len` bytes and returns a pointer to them, for the host to fill.
///
/// This toy allocator intentionally leaks the reservation: the host only uses it for
/// the duration of one `callBytes` call and the test inputs are tiny.
#[unsafe(no_mangle)]
pub extern "C" fn wasmcore_alloc(len: i32) -> i32 {
    let len = if len < 0 { 0 } else { len as usize };
    let mut buffer = Vec::<u8>::with_capacity(len);
    let ptr = buffer.as_mut_ptr();
    core::mem::forget(buffer);
    ptr as u32 as i32
}

/// XORs `input` with `XOR_KEY` and returns `(output_ptr << 32) | output_len`.
///
/// # Safety of the raw pointer reads
///
/// WasmCore's host side guarantees that `ptr..ptr + len` lies inside the exported
/// linear memory and remains untouched for the duration of the call.
#[unsafe(no_mangle)]
pub extern "C" fn bytes_xor(ptr: i32, len: i32) -> i64 {
    let input: &[u8] = if len <= 0 {
        &[]
    } else {
        // SAFETY: see the function docs; the host validates the range before calling.
        unsafe { core::slice::from_raw_parts(ptr as u32 as *const u8, len as usize) }
    };

    let result: Vec<u8> = input.iter().map(|byte| byte ^ XOR_KEY).collect();

    OUTPUT_BUFFER.with(|cell| {
        let mut output = cell.borrow_mut();
        *output = result;
        let ptr = output.as_ptr() as u32 as u64;
        let len = output.len() as u32 as u64;
        ((ptr << 32) | len) as i64
    })
}
