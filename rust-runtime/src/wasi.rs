//! Minimal, sandboxed WASI Preview 1 (`wasi_snapshot_preview1`) host implementation.
//!
//! Avoids pulling in `wasmtime-wasi` (which enables `component-model` and `async` and
//! substantially inflates every bundled native binary). Only safe, non-filesystem host
//! calls are implemented; filesystem and socket operations are denied by default.

use std::fmt;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use wasmtime::{Caller, Linker, Memory};

use crate::{StoreData, load_failure};

const WASI_MODULE: &str = "wasi_snapshot_preview1";

const ERRNO_SUCCESS: i32 = 0;
const ERRNO_BADF: i32 = 8;
const ERRNO_FAULT: i32 = 21;
const ERRNO_INVAL: i32 = 28;
const ERRNO_IO: i32 = 29;
const ERRNO_NOSYS: i32 = 52;

const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;

const FILETYPE_CHARACTER_DEVICE: u8 = 2;
/// `rights::fd_write` (bit 6).
const RIGHTS_FD_WRITE: u64 = 1 << 6;

const FD_STDOUT: i32 = 1;
const FD_STDERR: i32 = 2;

/// Immutable configuration passed from Java when instantiating or reloading a module.
#[derive(Clone, Debug)]
pub(crate) struct WasiConfig {
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) capture_output: bool,
    pub(crate) max_output_bytes: usize,
    pub(crate) allow_clock: bool,
    pub(crate) allow_random: bool,
}

/// Capped in-memory byte buffer for stdout or stderr.
struct OutputBuffer {
    capture: bool,
    max_bytes: usize,
    bytes: Vec<u8>,
}

impl OutputBuffer {
    fn new(capture: bool, max_bytes: usize) -> Self {
        Self {
            capture,
            max_bytes,
            bytes: Vec::new(),
        }
    }

    fn write(&mut self, chunk: &[u8]) {
        if !self.capture || self.max_bytes == 0 || chunk.is_empty() {
            return;
        }
        let remaining = self.max_bytes.saturating_sub(self.bytes.len());
        if remaining == 0 {
            return;
        }
        let to_copy = chunk.len().min(remaining);
        self.bytes.extend_from_slice(&chunk[..to_copy]);
    }

    fn drain(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }
}

/// Per-store WASI Preview 1 state.
pub(crate) struct WasiState {
    args: Vec<Vec<u8>>,
    env: Vec<Vec<u8>>,
    stdout: OutputBuffer,
    stderr: OutputBuffer,
    allow_clock: bool,
    allow_random: bool,
    monotonic_start: Instant,
}

impl WasiState {
    pub(crate) fn new(config: &WasiConfig) -> Self {
        let args = config
            .args
            .iter()
            .map(|arg| {
                let mut bytes = arg.as_bytes().to_vec();
                bytes.push(0);
                bytes
            })
            .collect();
        let env = config
            .env
            .iter()
            .map(|(k, v)| {
                let mut bytes = Vec::with_capacity(k.len() + 1 + v.len() + 1);
                bytes.extend_from_slice(k.as_bytes());
                bytes.push(b'=');
                bytes.extend_from_slice(v.as_bytes());
                bytes.push(0);
                bytes
            })
            .collect();
        Self {
            args,
            env,
            stdout: OutputBuffer::new(config.capture_output, config.max_output_bytes),
            stderr: OutputBuffer::new(config.capture_output, config.max_output_bytes),
            allow_clock: config.allow_clock,
            allow_random: config.allow_random,
            monotonic_start: Instant::now(),
        }
    }

    pub(crate) fn drain_stdout(&mut self) -> Vec<u8> {
        self.stdout.drain()
    }

    pub(crate) fn drain_stderr(&mut self) -> Vec<u8> {
        self.stderr.drain()
    }
}

/// Raised by `wasi_snapshot_preview1::proc_exit` so guest exit becomes a catchable Java
/// exception instead of terminating the JVM.
#[derive(Debug)]
pub(crate) struct ProcExit {
    pub(crate) code: i32,
}

impl fmt::Display for ProcExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly module exited with status code {}",
            self.code
        )
    }
}

impl std::error::Error for ProcExit {}

fn guest_memory(caller: &mut Caller<'_, StoreData>) -> Option<Memory> {
    caller.get_export("memory").and_then(|ext| ext.into_memory())
}

fn write_u32_le(mem: &mut [u8], ptr: usize, value: u32) -> bool {
    let Some(end) = ptr.checked_add(4) else {
        return false;
    };
    let Some(dst) = mem.get_mut(ptr..end) else {
        return false;
    };
    dst.copy_from_slice(&value.to_le_bytes());
    true
}

fn write_u64_le(mem: &mut [u8], ptr: usize, value: u64) -> bool {
    let Some(end) = ptr.checked_add(8) else {
        return false;
    };
    let Some(dst) = mem.get_mut(ptr..end) else {
        return false;
    };
    dst.copy_from_slice(&value.to_le_bytes());
    true
}

fn read_u32_le(mem: &[u8], ptr: usize) -> Option<u32> {
    let end = ptr.checked_add(4)?;
    let slice = mem.get(ptr..end)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

fn write_string_table(
    mem: &mut [u8],
    ptrs_offset: usize,
    buf_offset: usize,
    entries: &[Vec<u8>],
) -> i32 {
    let mut ptr_cursor = ptrs_offset;
    let mut buf_cursor = buf_offset;
    for entry in entries {
        let Some(ptr_val) = u32::try_from(buf_cursor).ok() else {
            return ERRNO_FAULT;
        };
        if !write_u32_le(mem, ptr_cursor, ptr_val) {
            return ERRNO_FAULT;
        }
        let Some(buf_end) = buf_cursor.checked_add(entry.len()) else {
            return ERRNO_FAULT;
        };
        let Some(dst) = mem.get_mut(buf_cursor..buf_end) else {
            return ERRNO_FAULT;
        };
        dst.copy_from_slice(entry);
        let Some(next_ptr) = ptr_cursor.checked_add(4) else {
            return ERRNO_FAULT;
        };
        ptr_cursor = next_ptr;
        buf_cursor = buf_end;
    }
    ERRNO_SUCCESS
}

/// Registers the minimal `wasi_snapshot_preview1` imports on `linker`.
pub(crate) fn register_wasi_preview1(linker: &mut Linker<StoreData>) -> Result<()> {
    let wrap_err = |name: &str, err: wasmtime::Error| {
        load_failure(format!(
            "failed to register WASI import `{WASI_MODULE}.{name}`: {:#}",
            anyhow::Error::from(err)
        ))
    };

    linker
        .func_wrap(
            WASI_MODULE,
            "fd_write",
            |mut caller: Caller<'_, StoreData>,
             fd: i32,
             iovs: i32,
             iovs_len: i32,
             nwritten: i32|
             -> i32 {
                if fd != FD_STDOUT && fd != FD_STDERR {
                    return ERRNO_BADF;
                }
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let iovs_ptr = iovs as u32 as usize;
                let count = iovs_len as u32 as usize;
                let nwritten_ptr = nwritten as u32 as usize;

                // Collect slices while borrowing memory immutably, then write to StoreData.
                let mut total: usize = 0;
                let mut chunks: Vec<Vec<u8>> = Vec::with_capacity(count);
                {
                    let data = memory.data(&caller);
                    for i in 0..count {
                        let Some(entry_off) = i.checked_mul(8).and_then(|o| iovs_ptr.checked_add(o))
                        else {
                            return ERRNO_FAULT;
                        };
                        let Some(buf_ptr) = read_u32_le(data, entry_off) else {
                            return ERRNO_FAULT;
                        };
                        let Some(buf_len) = read_u32_le(data, entry_off + 4) else {
                            return ERRNO_FAULT;
                        };
                        let start = buf_ptr as usize;
                        let len = buf_len as usize;
                        let Some(end) = start.checked_add(len) else {
                            return ERRNO_FAULT;
                        };
                        let Some(slice) = data.get(start..end) else {
                            return ERRNO_FAULT;
                        };
                        chunks.push(slice.to_vec());
                        total = total.saturating_add(len);
                    }
                }

                let Some(wasi) = caller.data_mut().wasi.as_mut() else {
                    return ERRNO_NOSYS;
                };
                let target = if fd == FD_STDOUT {
                    &mut wasi.stdout
                } else {
                    &mut wasi.stderr
                };
                for chunk in &chunks {
                    target.write(chunk);
                }

                let total_u32 = u32::try_from(total).unwrap_or(u32::MAX);
                let data_mut = memory.data_mut(&mut caller);
                if !write_u32_le(data_mut, nwritten_ptr, total_u32) {
                    return ERRNO_FAULT;
                }
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| wrap_err("fd_write", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "fd_fdstat_get",
            |mut caller: Caller<'_, StoreData>, fd: i32, buf: i32| -> i32 {
                if fd != FD_STDOUT && fd != FD_STDERR {
                    return ERRNO_BADF;
                }
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let ptr = buf as u32 as usize;
                let Some(end) = ptr.checked_add(24) else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                let Some(dst) = data.get_mut(ptr..end) else {
                    return ERRNO_FAULT;
                };
                // fdstat_t: filetype (u8), pad (u8), flags (u16), pad (4B),
                // rights_base (u64), rights_inheriting (u64).
                dst.fill(0);
                dst[0] = FILETYPE_CHARACTER_DEVICE;
                dst[8..16].copy_from_slice(&RIGHTS_FD_WRITE.to_le_bytes());
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| wrap_err("fd_fdstat_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "random_get",
            |mut caller: Caller<'_, StoreData>, buf: i32, buf_len: i32| -> i32 {
                let allowed = caller
                    .data()
                    .wasi
                    .as_ref()
                    .is_some_and(|wasi| wasi.allow_random);
                if !allowed {
                    return ERRNO_NOSYS;
                }
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let start = buf as u32 as usize;
                let len = buf_len as u32 as usize;
                let Some(end) = start.checked_add(len) else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                let Some(dst) = data.get_mut(start..end) else {
                    return ERRNO_FAULT;
                };
                match getrandom::fill(dst) {
                    Ok(()) => ERRNO_SUCCESS,
                    Err(_) => ERRNO_IO,
                }
            },
        )
        .map_err(|e| wrap_err("random_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "clock_time_get",
            |mut caller: Caller<'_, StoreData>, clock_id: i32, _precision: i64, time_ptr: i32| -> i32 {
                let Some((allow_clock, start)) = caller
                    .data()
                    .wasi
                    .as_ref()
                    .map(|w| (w.allow_clock, w.monotonic_start))
                else {
                    return ERRNO_NOSYS;
                };
                if !allow_clock {
                    return ERRNO_NOSYS;
                }
                let nanos: u64 = match clock_id {
                    CLOCK_REALTIME => SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
                        .unwrap_or(0),
                    CLOCK_MONOTONIC => start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    _ => return ERRNO_INVAL,
                };
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                if write_u64_le(data, time_ptr as u32 as usize, nanos) {
                    ERRNO_SUCCESS
                } else {
                    ERRNO_FAULT
                }
            },
        )
        .map_err(|e| wrap_err("clock_time_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "clock_res_get",
            |mut caller: Caller<'_, StoreData>, clock_id: i32, res_ptr: i32| -> i32 {
                let allowed = caller
                    .data()
                    .wasi
                    .as_ref()
                    .is_some_and(|w| w.allow_clock);
                if !allowed {
                    return ERRNO_NOSYS;
                }
                let resolution_ns: u64 = match clock_id {
                    CLOCK_REALTIME => 1_000,
                    CLOCK_MONOTONIC => 1,
                    _ => return ERRNO_INVAL,
                };
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                if write_u64_le(data, res_ptr as u32 as usize, resolution_ns) {
                    ERRNO_SUCCESS
                } else {
                    ERRNO_FAULT
                }
            },
        )
        .map_err(|e| wrap_err("clock_res_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "sched_yield",
            |_caller: Caller<'_, StoreData>| -> i32 {
                std::thread::yield_now();
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| wrap_err("sched_yield", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "args_sizes_get",
            |mut caller: Caller<'_, StoreData>, argc_ptr: i32, buf_size_ptr: i32| -> i32 {
                let Some((argc, buf_size)) = caller.data().wasi.as_ref().map(|w| {
                    let count = w.args.len();
                    let bytes: usize = w.args.iter().map(Vec::len).sum();
                    (count, bytes)
                }) else {
                    return ERRNO_NOSYS;
                };
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let (Ok(argc_u32), Ok(size_u32)) =
                    (u32::try_from(argc), u32::try_from(buf_size))
                else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                if write_u32_le(data, argc_ptr as u32 as usize, argc_u32)
                    && write_u32_le(data, buf_size_ptr as u32 as usize, size_u32)
                {
                    ERRNO_SUCCESS
                } else {
                    ERRNO_FAULT
                }
            },
        )
        .map_err(|e| wrap_err("args_sizes_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "args_get",
            |mut caller: Caller<'_, StoreData>, argv_ptr: i32, argv_buf_ptr: i32| -> i32 {
                let Some(args) = caller.data().wasi.as_ref().map(|w| w.args.clone()) else {
                    return ERRNO_NOSYS;
                };
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                write_string_table(
                    data,
                    argv_ptr as u32 as usize,
                    argv_buf_ptr as u32 as usize,
                    &args,
                )
            },
        )
        .map_err(|e| wrap_err("args_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "environ_sizes_get",
            |mut caller: Caller<'_, StoreData>, count_ptr: i32, buf_size_ptr: i32| -> i32 {
                let Some((count, buf_size)) = caller.data().wasi.as_ref().map(|w| {
                    let count = w.env.len();
                    let bytes: usize = w.env.iter().map(Vec::len).sum();
                    (count, bytes)
                }) else {
                    return ERRNO_NOSYS;
                };
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let (Ok(count_u32), Ok(size_u32)) =
                    (u32::try_from(count), u32::try_from(buf_size))
                else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                if write_u32_le(data, count_ptr as u32 as usize, count_u32)
                    && write_u32_le(data, buf_size_ptr as u32 as usize, size_u32)
                {
                    ERRNO_SUCCESS
                } else {
                    ERRNO_FAULT
                }
            },
        )
        .map_err(|e| wrap_err("environ_sizes_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "environ_get",
            |mut caller: Caller<'_, StoreData>, environ_ptr: i32, environ_buf_ptr: i32| -> i32 {
                let Some(env) = caller.data().wasi.as_ref().map(|w| w.env.clone()) else {
                    return ERRNO_NOSYS;
                };
                let Some(memory) = guest_memory(&mut caller) else {
                    return ERRNO_FAULT;
                };
                let data = memory.data_mut(&mut caller);
                write_string_table(
                    data,
                    environ_ptr as u32 as usize,
                    environ_buf_ptr as u32 as usize,
                    &env,
                )
            },
        )
        .map_err(|e| wrap_err("environ_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "proc_exit",
            |_caller: Caller<'_, StoreData>, code: i32| -> wasmtime::Result<()> {
                Err(wasmtime::Error::new(ProcExit { code }))
            },
        )
        .map_err(|e| wrap_err("proc_exit", e))?;

    // Filesystem / descriptor denials so wasm32-wasip1 stdlib modules link cleanly
    // without granting any host filesystem or network access.
    linker
        .func_wrap(
            WASI_MODULE,
            "fd_close",
            |_caller: Caller<'_, StoreData>, _fd: i32| -> i32 { ERRNO_BADF },
        )
        .map_err(|e| wrap_err("fd_close", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "fd_read",
            |_caller: Caller<'_, StoreData>,
             _fd: i32,
             _iovs: i32,
             _iovs_len: i32,
             _nread: i32|
             -> i32 { ERRNO_BADF },
        )
        .map_err(|e| wrap_err("fd_read", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "fd_seek",
            |_caller: Caller<'_, StoreData>,
             _fd: i32,
             _offset: i64,
             _whence: i32,
             _newoffset: i32|
             -> i32 { ERRNO_BADF },
        )
        .map_err(|e| wrap_err("fd_seek", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "fd_prestat_get",
            |_caller: Caller<'_, StoreData>, _fd: i32, _buf: i32| -> i32 { ERRNO_BADF },
        )
        .map_err(|e| wrap_err("fd_prestat_get", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "fd_prestat_dir_name",
            |_caller: Caller<'_, StoreData>, _fd: i32, _path: i32, _path_len: i32| -> i32 {
                ERRNO_BADF
            },
        )
        .map_err(|e| wrap_err("fd_prestat_dir_name", e))?;

    linker
        .func_wrap(
            WASI_MODULE,
            "path_open",
            |_caller: Caller<'_, StoreData>,
             _dirfd: i32,
             _dirflags: i32,
             _path: i32,
             _path_len: i32,
             _oflags: i32,
             _fs_rights_base: i64,
             _fs_rights_inheriting: i64,
             _fdflags: i32,
             _fd: i32|
             -> i32 { ERRNO_NOSYS },
        )
        .map_err(|e| wrap_err("path_open", e))?;

    Ok(())
}
