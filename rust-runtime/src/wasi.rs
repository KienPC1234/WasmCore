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
const IOV_MAX: usize = 1024;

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

    /// Captures the bytes and prepares callback text when enabled. Each budget
    /// is capped at `max_bytes` between drains of this stream.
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
        self.streamed_bytes = 0;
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
    register_wasi_preview1_with_output(linker, invoke_output_callback)
}

fn register_wasi_preview1_with_output(
    linker: &mut Linker<StoreData>,
    dispatch_output: impl Fn(&GlobalObject, &str) + Send + Sync + 'static,
) -> Result<()> {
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
            move |mut caller: Caller<'_, StoreData>,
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

                // Bound the host copy even if the guest repeats slices.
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
                let mut merged = Vec::new();
                {
                    let data = memory.data(&caller);
                    if iovs_end > data.len() || nwritten_end > data.len() {
                        return ERRNO_FAULT;
                    }
                    if count > IOV_MAX {
                        return ERRNO_INVAL;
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
                        let take = slice.len().min(max_copy - merged.len());
                        let new_len = merged.len() + take;
                        if new_len > merged.capacity() {
                            let capacity = merged.capacity().saturating_mul(2).max(new_len);
                            merged.reserve_exact(capacity.min(max_copy) - merged.len());
                        }
                        merged.extend_from_slice(&slice[..take]);
                        total = total.saturating_add(len);
                    }
                }

                // Publish the validated byte count before changing capture or callback state.
                let total_u32 = u32::try_from(total).unwrap_or(u32::MAX);
                memory.data_mut(&mut caller)[nwritten_ptr..nwritten_end]
                    .copy_from_slice(&total_u32.to_le_bytes());

                let Some(wasi) = caller.data_mut().wasi.as_mut() else {
                    return ERRNO_NOSYS;
                };
                let target = if fd == FD_STDOUT {
                    &mut wasi.stdout
                } else {
                    &mut wasi.stderr
                };
                if let Some((callback, text)) = target.write(&merged) {
                    dispatch_output(&callback, &text);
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
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use wasmtime::{Engine, Instance, Module, Store};

    const MEMORY_END: i32 = 65_536;

    const WASI_PROBES: &str = r#"(module
        (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "args_get" (func $args_get (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "environ_sizes_get" (func $environ_sizes_get (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "environ_get" (func $environ_get (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "clock_time_get" (func $clock_time_get (param i32 i64 i32) (result i32)))
        (import "wasi_snapshot_preview1" "clock_res_get" (func $clock_res_get (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "random_get" (func $random_get (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
        (memory (export "memory") 1)
        (func (export "args_sizes_get") (param i32 i32) (result i32)
            (call $args_sizes_get (local.get 0) (local.get 1)))
        (func (export "args_get") (param i32 i32) (result i32)
            (call $args_get (local.get 0) (local.get 1)))
        (func (export "environ_sizes_get") (param i32 i32) (result i32)
            (call $environ_sizes_get (local.get 0) (local.get 1)))
        (func (export "environ_get") (param i32 i32) (result i32)
            (call $environ_get (local.get 0) (local.get 1)))
        (func (export "clock_time_get") (param i32 i32) (result i32)
            (call $clock_time_get (local.get 0) (i64.const 0) (local.get 1)))
        (func (export "clock_res_get") (param i32 i32) (result i32)
            (call $clock_res_get (local.get 0) (local.get 1)))
        (func (export "random_get") (param i32 i32) (result i32)
            (call $random_get (local.get 0) (local.get 1)))
        (func (export "proc_exit") (param i32)
            (call $proc_exit (local.get 0))))"#;

    const FD_WRITE_PROBE: &str = r#"(module
        (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (func (export "fd_write") (param i32 i32 i32 i32) (result i32)
            (call $fd_write (local.get 0) (local.get 1) (local.get 2) (local.get 3))))"#;

    fn config() -> WasiConfig {
        WasiConfig {
            args: Vec::new(),
            env: Vec::new(),
            capture_output: false,
            max_output_bytes: 0,
            allow_clock: false,
            allow_random: false,
            on_stdout: None,
            on_stderr: None,
        }
    }

    fn instantiate(
        linker: &Linker<StoreData>,
        wat: &str,
        config: &WasiConfig,
    ) -> (Store<StoreData>, Instance) {
        let engine = linker.engine();
        let module = Module::new(engine, wat).unwrap();
        let mut store = Store::new(
            engine,
            crate::build_store_data(1024 * 1024, Arc::new(AtomicBool::new(false)), Some(config)),
        );
        let instance = linker.instantiate(&mut store, &module).unwrap();
        (store, instance)
    }

    fn instantiate_wasi(wat: &str, config: &WasiConfig) -> (Store<StoreData>, Instance) {
        let mut linker = Linker::new(&Engine::default());
        register_wasi_preview1(&mut linker).unwrap();
        instantiate(&linker, wat, config)
    }

    #[test]
    fn args_get_writes_null_terminated_strings_and_pointers() {
        let config = WasiConfig {
            args: vec!["guest".into(), "--flag".into()],
            ..config()
        };
        let (mut store, instance) = instantiate_wasi(WASI_PROBES, &config);
        let sizes = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "args_sizes_get")
            .unwrap();
        let get = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "args_get")
            .unwrap();
        let memory = instance.get_memory(&mut store, "memory").unwrap();

        assert_eq!(sizes.call(&mut store, (0, 4)).unwrap(), ERRNO_SUCCESS);
        assert_eq!(get.call(&mut store, (8, 32)).unwrap(), ERRNO_SUCCESS);
        let data = memory.data(&store);
        assert_eq!(read_u32_le(data, 0), Some(2));
        assert_eq!(read_u32_le(data, 4), Some(13));
        assert_eq!(read_u32_le(data, 8), Some(32));
        assert_eq!(read_u32_le(data, 12), Some(38));
        assert_eq!(&data[32..45], b"guest\0--flag\0");
        assert_eq!(
            sizes.call(&mut store, (0, MEMORY_END - 3)).unwrap(),
            ERRNO_FAULT
        );
        assert_eq!(
            get.call(&mut store, (8, MEMORY_END - 12)).unwrap(),
            ERRNO_FAULT
        );
    }

    #[test]
    fn environ_get_writes_key_value_strings_and_pointers() {
        let config = WasiConfig {
            env: vec![("MODE".into(), "test".into()), ("EMPTY".into(), "".into())],
            ..config()
        };
        let (mut store, instance) = instantiate_wasi(WASI_PROBES, &config);
        let sizes = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "environ_sizes_get")
            .unwrap();
        let get = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "environ_get")
            .unwrap();
        let memory = instance.get_memory(&mut store, "memory").unwrap();

        assert_eq!(sizes.call(&mut store, (0, 4)).unwrap(), ERRNO_SUCCESS);
        assert_eq!(get.call(&mut store, (8, 32)).unwrap(), ERRNO_SUCCESS);
        let data = memory.data(&store);
        assert_eq!(read_u32_le(data, 0), Some(2));
        assert_eq!(read_u32_le(data, 4), Some(17));
        assert_eq!(read_u32_le(data, 8), Some(32));
        assert_eq!(read_u32_le(data, 12), Some(42));
        assert_eq!(&data[32..49], b"MODE=test\0EMPTY=\0");
        assert_eq!(
            sizes.call(&mut store, (0, MEMORY_END - 3)).unwrap(),
            ERRNO_FAULT
        );
        assert_eq!(
            get.call(&mut store, (8, MEMORY_END - 16)).unwrap(),
            ERRNO_FAULT
        );
    }

    #[test]
    fn clock_calls_support_realtime_and_monotonic_and_check_permissions() {
        let config = WasiConfig {
            allow_clock: true,
            ..config()
        };
        let (mut store, instance) = instantiate_wasi(WASI_PROBES, &config);
        let time = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "clock_time_get")
            .unwrap();
        let res = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "clock_res_get")
            .unwrap();
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        let read_clock_value = |store: &Store<StoreData>, offset| {
            u64::from_le_bytes(memory.data(store)[offset..offset + 8].try_into().unwrap())
        };

        assert_eq!(
            time.call(&mut store, (CLOCK_REALTIME, 0)).unwrap(),
            ERRNO_SUCCESS
        );
        assert!(read_clock_value(&store, 0) > 0);
        let start = store.data().wasi.as_ref().unwrap().monotonic_start;
        let before = start.elapsed().as_nanos();
        assert_eq!(
            time.call(&mut store, (CLOCK_MONOTONIC, 8)).unwrap(),
            ERRNO_SUCCESS
        );
        let after = start.elapsed().as_nanos();
        assert!((before..=after).contains(&u128::from(read_clock_value(&store, 8))));

        assert_eq!(
            res.call(&mut store, (CLOCK_REALTIME, 16)).unwrap(),
            ERRNO_SUCCESS
        );
        assert_eq!(read_clock_value(&store, 16), 1_000);
        assert_eq!(
            res.call(&mut store, (CLOCK_MONOTONIC, 24)).unwrap(),
            ERRNO_SUCCESS
        );
        assert_eq!(read_clock_value(&store, 24), 1);

        for call in [&time, &res] {
            assert_eq!(call.call(&mut store, (i32::MAX, 0)).unwrap(), ERRNO_INVAL);
        }
        store.data_mut().wasi.as_mut().unwrap().allow_clock = false;
        for call in [&time, &res] {
            assert_eq!(
                call.call(&mut store, (CLOCK_REALTIME, 0)).unwrap(),
                ERRNO_NOSYS
            );
        }
    }

    #[test]
    fn random_get_fills_guest_memory_and_checks_bounds_and_permissions() {
        let config = WasiConfig {
            allow_random: true,
            ..config()
        };
        let (mut store, instance) = instantiate_wasi(WASI_PROBES, &config);
        let get = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "random_get")
            .unwrap();
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        assert_eq!(get.call(&mut store, (1, 32)).unwrap(), ERRNO_SUCCESS);
        let data = memory.data(&store);
        assert_ne!(data[1..33], [0; 32]);
        assert_eq!(data[0], 0);
        assert_eq!(data[33], 0);
        assert_eq!(
            get.call(&mut store, (MEMORY_END - 1, 2)).unwrap(),
            ERRNO_FAULT
        );

        store.data_mut().wasi.as_mut().unwrap().allow_random = false;
        assert_eq!(get.call(&mut store, (1, 32)).unwrap(), ERRNO_NOSYS);
    }

    #[test]
    fn proc_exit_preserves_the_exact_exit_code() {
        let (mut store, instance) = instantiate_wasi(WASI_PROBES, &config());
        let exit = instance
            .get_typed_func::<i32, ()>(&mut store, "proc_exit")
            .unwrap();
        let error = exit.call(&mut store, 0x1234_5678).unwrap_err();
        assert_eq!(error.downcast_ref::<ProcExit>().unwrap().code, 0x1234_5678);
    }

    #[test]
    fn fd_write_rejects_in_bounds_iov_count_above_limit() {
        let (mut store, instance) = instantiate_wasi(FD_WRITE_PROBE, &config());
        let write = instance
            .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, "fd_write")
            .unwrap();
        let count = IOV_MAX as i32;
        // The zeroed iovec entries are individually valid and there is no output budget.
        assert_eq!(
            write
                .call(&mut store, (FD_STDOUT, 0, count, MEMORY_END - 4))
                .unwrap(),
            ERRNO_SUCCESS
        );
        assert_eq!(
            write
                .call(&mut store, (FD_STDOUT, 0, count + 1, MEMORY_END - 4))
                .unwrap(),
            ERRNO_INVAL
        );
        assert_eq!(
            write
                .call(&mut store, (FD_STDOUT, 0, count + 1, MEMORY_END - 3))
                .unwrap(),
            ERRNO_FAULT
        );
    }

    #[test]
    fn fd_write_delivers_utf8_split_across_iovecs_in_one_callback() {
        let config = WasiConfig {
            capture_output: true,
            max_output_bytes: 4,
            // The test dispatches text to Rust without accessing the Java reference.
            on_stdout: Some(Arc::new(GlobalObject::null())),
            ..config()
        };
        let received = Arc::new(Mutex::new(Vec::new()));
        let callback_output = received.clone();
        let mut linker = Linker::new(&Engine::default());
        register_wasi_preview1_with_output(&mut linker, move |_, text| {
            callback_output.lock().unwrap().push(text.to_owned());
        })
        .unwrap();
        let (mut store, instance) = instantiate(&linker, FD_WRITE_PROBE, &config);
        let write = instance
            .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, "fd_write")
            .unwrap();
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        let data = memory.data_mut(&mut store);
        assert!(write_u32_le(data, 0, 64));
        assert!(write_u32_le(data, 4, 2));
        assert!(write_u32_le(data, 8, 80));
        assert!(write_u32_le(data, 12, 2));
        let utf8 = "🦀".as_bytes();
        data[64..66].copy_from_slice(&utf8[..2]);
        data[80..82].copy_from_slice(&utf8[2..]);

        assert_eq!(
            write.call(&mut store, (FD_STDOUT, 0, 2, 16)).unwrap(),
            ERRNO_SUCCESS
        );
        assert_eq!(read_u32_le(memory.data(&store), 16), Some(4));
        assert_eq!(*received.lock().unwrap(), ["🦀"]);
        assert_eq!(store.data_mut().wasi.as_mut().unwrap().drain_stdout(), utf8);
    }

    #[test]
    fn draining_one_stream_renews_its_output_budgets() {
        let callback = Arc::new(GlobalObject::null());
        let config = WasiConfig {
            capture_output: true,
            max_output_bytes: 3,
            on_stdout: Some(callback.clone()),
            on_stderr: Some(callback),
            ..config()
        };
        let mut wasi = WasiState::new(&config);

        assert_eq!(wasi.stdout.write(b"ab").unwrap().1, "ab");
        assert_eq!(wasi.stdout.write(b"cde").unwrap().1, "c");
        assert!(wasi.stdout.write(b"f").is_none());
        assert_eq!(wasi.stderr.write(b"1234").unwrap().1, "123");

        assert_eq!(wasi.drain_stdout(), b"abc");
        assert_eq!(wasi.stdout.remaining_stream(), 3);
        assert_eq!(wasi.stderr.remaining_stream(), 0);
        assert_eq!(wasi.stdout.write(b"ghij").unwrap().1, "ghi");
        assert_eq!(wasi.drain_stdout(), b"ghi");
        assert_eq!(wasi.drain_stderr(), b"123");
        assert_eq!(wasi.stderr.remaining_stream(), 3);

        let mut stream_only = OutputBuffer::new(false, 3, config.on_stdout);
        assert_eq!(stream_only.write(b"abcd").unwrap().1, "abc");
        assert!(stream_only.write(b"e").is_none());
        assert!(stream_only.drain().is_empty());
        assert_eq!(stream_only.write(b"f").unwrap().1, "f");
    }

    #[test]
    fn fd_write_rejects_huge_iovs_and_caps_capture() {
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
        let config = WasiConfig {
            capture_output: true,
            max_output_bytes: 5,
            ..config()
        };
        let (mut store, instance) = instantiate_wasi(wat, &config);

        let huge = instance
            .get_typed_func::<(), i32>(&mut store, "write_huge_iovs")
            .unwrap();
        assert_eq!(huge.call(&mut store, ()).unwrap(), ERRNO_FAULT);

        let out_of_bounds = instance
            .get_typed_func::<(), i32>(&mut store, "write_out_of_bounds_count")
            .unwrap();
        assert_eq!(out_of_bounds.call(&mut store, ()).unwrap(), ERRNO_FAULT);
        assert!(
            store
                .data_mut()
                .wasi
                .as_mut()
                .unwrap()
                .drain_stdout()
                .is_empty()
        );

        let repeated = instance
            .get_typed_func::<(), i32>(&mut store, "write_repeated")
            .unwrap();
        assert_eq!(repeated.call(&mut store, ()).unwrap(), 24);
        assert_eq!(
            store.data_mut().wasi.as_mut().unwrap().drain_stdout(),
            b"hello"
        );
    }
}
