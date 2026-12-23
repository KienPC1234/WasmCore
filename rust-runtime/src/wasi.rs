//! Minimal, sandboxed WASI Preview 1 (`wasi_snapshot_preview1`) host implementation.
//!
//! Avoids pulling in `wasmtime-wasi` (which enables `component-model` and `async` and
//! substantially inflates every bundled native binary). Only safe, non-filesystem host
//! calls are implemented; filesystem and socket operations are denied by default.

use std::fmt;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use jni::{JValue, JavaVM};
use wasmtime::{Caller, Linker, Memory};

use crate::{GlobalObject, StoreData, load_failure, metadata, take_pending_exception};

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
    pub(crate) on_stdout: Option<Arc<GlobalObject>>,
    pub(crate) on_stderr: Option<Arc<GlobalObject>>,
}

/// Capped in-memory byte buffer plus optional streaming callback for stdout or stderr.
struct OutputBuffer {
    capture: bool,
    max_bytes: usize,
    bytes: Vec<u8>,
    streamed_bytes: usize,
    callback: Option<Arc<GlobalObject>>,
}

impl OutputBuffer {
    fn new(capture: bool, max_bytes: usize, callback: Option<Arc<GlobalObject>>) -> Self {
        Self {
            capture,
            max_bytes,
            bytes: Vec::new(),
            streamed_bytes: 0,
            callback,
        }
    }

    /// Writes `chunk` to the capture buffer (if enabled) and returns the slice to
    /// stream to the Java callback (capped at `max_bytes`), if a callback is configured.
    fn write(&mut self, chunk: &[u8]) -> Option<(Arc<GlobalObject>, String)> {
        if chunk.is_empty() || self.max_bytes == 0 {
            return None;
        }
        if self.capture {
            let remaining = self.max_bytes.saturating_sub(self.bytes.len());
            if remaining > 0 {
                let to_copy = chunk.len().min(remaining);
                self.bytes.extend_from_slice(&chunk[..to_copy]);
            }
        }
        if let Some(ref callback) = self.callback {
            let remaining = self.max_bytes.saturating_sub(self.streamed_bytes);
            if remaining > 0 {
                let to_stream = chunk.len().min(remaining);
                self.streamed_bytes = self.streamed_bytes.saturating_add(to_stream);
                let text = String::from_utf8_lossy(&chunk[..to_stream]).into_owned();
                return Some((callback.clone(), text));
            }
        }
        None
    }

    fn remaining_capture(&self) -> usize {
        if self.capture {
            self.max_bytes.saturating_sub(self.bytes.len())
        } else {
            0
        }
    }

    fn remaining_stream(&self) -> usize {
        if self.callback.is_some() {
            self.max_bytes.saturating_sub(self.streamed_bytes)
        } else {
            0
        }
    }

    fn drain(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }
}

/// Dispatches a chunk to a Java `Consumer<String>`, swallowing any thrown exception so
/// callback failures cannot crash the JVM or abort guest execution.
fn invoke_output_callback(callback: &GlobalObject, text: &str) {
    let Ok(vm) = JavaVM::singleton() else {
        return;
    };
    let _: jni::errors::Result<()> = vm.with_local_frame(4, |env| {
        let jtext = env.new_string(text)?;
        // SAFETY: read_wasi_config validates this Consumer, and String is an Object.
        let result = unsafe {
            metadata().consumer_accept.call(env, callback.as_ref(), [JValue::Object(jtext.as_ref())])
        };
        if result.is_err() && env.exception_check() {
            let description = take_pending_exception(env);
            eprintln!("[wasmcore] WASI output callback threw {description}");
        }
        Ok(())
    });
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
            stdout: OutputBuffer::new(
                config.capture_output,
                config.max_output_bytes,
                config.on_stdout.clone(),
            ),
            stderr: OutputBuffer::new(
                config.capture_output,
                config.max_output_bytes,
                config.on_stderr.clone(),
            ),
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

                // Validate the iovec table bounds before walking it and cap host-side
                // buffering strictly to the remaining capture/stream budget so a malicious
                // guest cannot trigger host OOM by passing huge iovs_len or repeating slices.
                let (remaining_capture, remaining_stream) = {
                    let Some(wasi) = caller.data().wasi.as_ref() else {
                        return ERRNO_NOSYS;
                    };
                    let target = if fd == FD_STDOUT {
                        &wasi.stdout
                    } else {
                        &wasi.stderr
                    };
                    (target.remaining_capture(), target.remaining_stream())
                };
                let max_copy = remaining_capture.max(remaining_stream);

                let Some(iovs_bytes) = count.checked_mul(8) else {
                    return ERRNO_FAULT;
                };
                let Some(iovs_end) = iovs_ptr.checked_add(iovs_bytes) else {
                    return ERRNO_FAULT;
                };
                let Some(nwritten_end) = nwritten_ptr.checked_add(4) else {
                    return ERRNO_FAULT;
                };

                let mut total: usize = 0;
                let mut copied: usize = 0;
                let mut chunks: Vec<Vec<u8>> = Vec::new();
                {
                    let data = memory.data(&caller);
                    if iovs_end > data.len() || nwritten_end > data.len() {
                        return ERRNO_FAULT;
                    }
                    for i in 0..count {
                        let entry_off = iovs_ptr + i * 8;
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
                        let copy_budget = max_copy.saturating_sub(copied);
                        if copy_budget > 0 && !slice.is_empty() {
                            let take = slice.len().min(copy_budget);
                            chunks.push(slice[..take].to_vec());
                            copied = copied.saturating_add(take);
                        }
                        total = total.saturating_add(len);
                    }
                }

                // Publish the validated byte count before changing capture or callback state.
                let total_u32 = u32::try_from(total).unwrap_or(u32::MAX);
                memory.data_mut(&mut caller)[nwritten_ptr..nwritten_end]
                    .copy_from_slice(&total_u32.to_le_bytes());

                let mut pending_callbacks: Vec<(Arc<GlobalObject>, String)> = Vec::new();
                let Some(wasi) = caller.data_mut().wasi.as_mut() else {
                    return ERRNO_NOSYS;
                };
                let target = if fd == FD_STDOUT {
                    &mut wasi.stdout
                } else {
                    &mut wasi.stderr
                };
                for chunk in &chunks {
                    if let Some(item) = target.write(chunk) {
                        pending_callbacks.push(item);
                    }
                }

                for (callback, text) in pending_callbacks {
                    invoke_output_callback(&callback, &text);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use wasmtime::{Engine, Module, Store};

    #[test]
    fn fd_write_rejects_huge_iovs_and_caps_capture() {
        let engine = Engine::default();
        let wat = r#"(module
            (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 64) "hello world!")
            (func (export "write_huge_iovs") (result i32)
                (call $fd_write (i32.const 1) (i32.const 0) (i32.const 0x7fffffff) (i32.const 16)))
            (func (export "write_out_of_bounds_count") (result i32)
                (i32.store (i32.const 0) (i32.const 64))
                (i32.store (i32.const 4) (i32.const 12))
                (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 65535)))
            (func (export "write_repeated") (result i32)
                ;; Two iovecs pointing to the same 12-byte buffer ("hello world!")
                (i32.store (i32.const 0) (i32.const 64))
                (i32.store (i32.const 4) (i32.const 12))
                (i32.store (i32.const 8) (i32.const 64))
                (i32.store (i32.const 12) (i32.const 12))
                (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 2) (i32.const 32)))
                (i32.load (i32.const 32))))"#;
        let module = Module::new(&engine, wat).unwrap();
        let mut linker: Linker<StoreData> = Linker::new(&engine);
        register_wasi_preview1(&mut linker).unwrap();

        let config = WasiConfig {
            args: Vec::new(),
            env: Vec::new(),
            capture_output: true,
            max_output_bytes: 5,
            allow_clock: false,
            allow_random: false,
            on_stdout: None,
            on_stderr: None,
        };
        let mut store = Store::new(
            &engine,
            crate::build_store_data(1024 * 1024, Arc::new(AtomicBool::new(false)), Some(&config)),
        );
        let instance = linker.instantiate(&mut store, &module).unwrap();

        let huge = instance
            .get_typed_func::<(), i32>(&mut store, "write_huge_iovs")
            .unwrap();
        assert_eq!(huge.call(&mut store, ()).unwrap(), ERRNO_FAULT);

        let out_of_bounds = instance
            .get_typed_func::<(), i32>(&mut store, "write_out_of_bounds_count")
            .unwrap();
        assert_eq!(out_of_bounds.call(&mut store, ()).unwrap(), ERRNO_FAULT);
        assert!(store.data_mut().wasi.as_mut().unwrap().drain_stdout().is_empty());

        let repeated = instance
            .get_typed_func::<(), i32>(&mut store, "write_repeated")
            .unwrap();
        assert_eq!(repeated.call(&mut store, ()).unwrap(), 24);
        assert_eq!(store.data_mut().wasi.as_mut().unwrap().drain_stdout(), b"hello");
    }
}
