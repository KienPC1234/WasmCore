//! WasmCore native runtime.
//!
//! A small `cdylib` that embeds [Wasmtime] and exposes a handle-based JNI surface to
//! `dev.wasmcore.internal.NativeBindings` in the Java library. Java never sees a native
//! pointer: modules are addressed through opaque `i64` handles.
//!
//! # Design
//!
//! * One [`Engine`] is shared by every loaded module (a global [`OnceLock`]). It is
//!   configured with `consume_fuel(true)` (bounded executed instructions) and
//!   `epoch_interruption(true)` (wall-clock deadlines and cooperative cancellation).
//! * Active modules live in a global `RwLock<HashMap<i64, Arc<InstanceSlot>>>`. The map
//!   lock is only held to look a handle up; calls clone the `Arc` and then lock the
//!   instance mutex, so a long-running call on one module never blocks `load`, `unload`
//!   or calls on other modules.
//! * `reload` compiles the replacement outside every lock, waits for in-flight calls on
//!   the target module, then swaps the instance under the map's read lock (which excludes
//!   a concurrent `unload`) and drops the old instance after all locks are released. A
//!   failed compile leaves the old instance untouched.
//! * **Resource limits**: every store has a [`StoreLimits`] limiter capping linear memory
//!   at the per-module budget plus fixed table/instance counts, so a guest cannot grow
//!   memory until the JVM runs out of memory.
//! * **Timeout and cancellation**: a single background ticker increments the engine epoch
//!   every [`EPOCH_TICK`]. Each store's epoch deadline callback re-arms itself every tick
//!   and interrupts the guest once its wall-clock deadline has passed or its cancellation
//!   flag was set from another thread.
//! * **Host functions**: Java callbacks are registered on the [`Linker`] under their
//!   declared `(module, name)` as `(i32, i32) -> i32` functions. Each closure holds a JNI
//!   global reference to the Java callback; guest invocations attach the current thread
//!   to the JVM, call `invoke(int, int)`, and turn Java exceptions into wasm traps.
//! * **Typed failures**: every failure is classified into a structured error that the JNI
//!   boundary turns into a specific Java exception (`WasmLoadException`,
//!   `WasmTrapException` + `TrapKind`, `WasmFuelExhaustedException`, `WasmTimeoutException`,
//!   `WasmCancelledException`, `WasmHostException`) while keeping readable messages.
//! * No Rust panic may cross the JNI boundary. Every export runs inside [`catch_unwind`].
//!
//! # Bulk data
//!
//! `callBytes` and `callBytesDirect` share one guest ABI (see [`WasmInstance::call_bytes`]).
//! The former copies through `byte[]`; the latter reads the input from and writes the
//! output straight into Java direct `ByteBuffer`s, avoiding intermediate Java/native
//! copies (the data is still copied into/out of the guest's isolated linear memory).
//!
//! # Extension points
//!
//! * **Per-store host state** – [`StoreData`] is attached to every Wasmtime store and is
//!   reachable from linker closures via `Caller<'_, StoreData>`.
//! * **WASI / additional host APIs** – register them in [`build_linker`] alongside the
//!   Java callbacks. WASI is intentionally not linked into the default native build:
//!   `wasmtime-wasi` forces Wasmtime's `component-model` and `async` features and would
//!   substantially grow every bundled native library.
//! * **Other host signatures** – [`invoke_java_host`] currently assumes
//!   `(i32, i32) -> i32`; adding more signatures means another linker registration path
//!   and matching Java functional interfaces.
//!
//! [Wasmtime]: https://wasmtime.dev

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use jni::objects::{GlobalRef, JByteArray, JByteBuffer, JClass, JObjectArray, JString, JThrowable, JValue};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jdouble, jint, jlong, jsize};
use jni::{JNIEnv, JavaVM};
use wasmtime::{
    Caller, Config, Engine, Instance, Linker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, Trap, UpdateDeadline,
};

// ---------------------------------------------------------------------------
// Java exception classes (slash-separated JVM names) and constructor signatures
// ---------------------------------------------------------------------------

const EXCEPTION_CLASS: &str = "dev/wasmcore/WasmExecutionException";
const LOAD_EXCEPTION_CLASS: &str = "dev/wasmcore/WasmLoadException";
const TRAP_EXCEPTION_CLASS: &str = "dev/wasmcore/WasmTrapException";
const FUEL_EXCEPTION_CLASS: &str = "dev/wasmcore/WasmFuelExhaustedException";
const TIMEOUT_EXCEPTION_CLASS: &str = "dev/wasmcore/WasmTimeoutException";
const CANCELLED_EXCEPTION_CLASS: &str = "dev/wasmcore/WasmCancelledException";
const HOST_EXCEPTION_CLASS: &str = "dev/wasmcore/WasmHostException";

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Fuel budget used by the Rust unit tests. The Java API always passes its own limit
/// (`WasmModuleOptions.DEFAULT_FUEL_LIMIT` by default) through JNI.
#[cfg(test)]
const DEFAULT_FUEL_PER_CALL: u64 = 10_000_000;

/// Linear-memory budget used by the Rust unit tests (Java defaults to 256 MiB).
#[cfg(test)]
const DEFAULT_MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Granularity of the epoch ticker thread: timeouts and cancellation requests are
/// noticed within roughly this interval.
const EPOCH_TICK: Duration = Duration::from_millis(10);

/// Table-element limit applied to every store (guards against runaway `table.grow`).
const TABLE_ELEMENTS_LIMIT: usize = 100_000;

/// wasm32 linear memory cannot exceed 4 GiB.
const MAX_MEMORY_LIMIT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Handle value that means "no module". Real handles start at 1.
const INVALID_HANDLE: i64 = 0;

// ---------------------------------------------------------------------------
// Global state
// ---------------------------------------------------------------------------

/// The single Wasmtime engine shared by all modules.
static ENGINE: OnceLock<Engine> = OnceLock::new();

/// Guards that the epoch ticker thread is spawned at most once.
static EPOCH_TICKER: OnceLock<()> = OnceLock::new();

/// Handle table: `handle -> Arc<InstanceSlot>`.
static INSTANCES: OnceLock<RwLock<HashMap<i64, Arc<InstanceSlot>>>> = OnceLock::new();

/// Compiled-module table: `compiled handle -> Arc<Module>` (from `WasmCore.compileModule`).
/// A `wasmtime::Module` is thread-safe and can instantiate any number of independent
/// stores/instances without recompiling the wasm bytes.
static COMPILED_MODULES: OnceLock<RwLock<HashMap<i64, Arc<Module>>>> = OnceLock::new();

/// Source of opaque module handles (shared by instances and compiled modules). Handles
/// are never reused, so a stale handle can never accidentally address a newer module.
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

/// The JVM the native library is loaded into. Captured on the first `load`/`reload` call
/// and used by host-function closures to attach the calling thread and invoke Java.
static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();

// ---------------------------------------------------------------------------
// Store state, limits, interruption and host failures
// ---------------------------------------------------------------------------

/// Why an in-flight guest call was interrupted by the epoch deadline callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InterruptReason {
    Timeout,
    Cancelled,
}

/// Host state attached to each Wasmtime [`Store`].
///
/// Besides the resource limiter and interruption bookkeeping, this is the designated
/// place for state that future host APIs need to share with linker closures via
/// `Caller<'_, StoreData>`.
struct StoreData {
    limits: StoreLimits,
    /// Shared with the handle slot so `cancel(handle)` can request cancellation from
    /// another thread without touching the (possibly busy) instance mutex.
    cancel_flag: Arc<AtomicBool>,
    /// Wall-clock deadline for the current call, if a timeout is configured.
    deadline: Option<Instant>,
    /// Set by the epoch callback right before it interrupts execution.
    interrupt_reason: Option<InterruptReason>,
}

/// Builds the store host state: resource limiter + interruption flags.
fn build_store_data(memory_limit_bytes: usize, cancel_flag: Arc<AtomicBool>) -> StoreData {
    let limits = StoreLimitsBuilder::new()
        .memory_size(memory_limit_bytes)
        .table_elements(TABLE_ELEMENTS_LIMIT)
        .memories(4)
        .tables(8)
        .instances(2)
        // Trap the guest instead of letting it spin on a failing `memory.grow`.
        .trap_on_grow_failure(true)
        .build();
    StoreData {
        limits,
        cancel_flag,
        deadline: None,
        interrupt_reason: None,
    }
}

/// A Java host callback exposed to a guest module under `module.name`.
struct HostFunctionSpec {
    module: String,
    name: String,
    callback: GlobalRef,
}

/// A handle-table slot: the instance mutex plus the cancellation flag shared with the
/// instance's store. Kept behind an `Arc` so calls and `cancel` never hold the map lock.
struct InstanceSlot {
    instance: Mutex<WasmInstance>,
    cancel_flag: Arc<AtomicBool>,
}

// ---------------------------------------------------------------------------
// Structured failure markers (turned into typed Java exceptions at the JNI boundary)
// ---------------------------------------------------------------------------

/// A failure while compiling, instantiating or registering a module.
#[derive(Debug)]
struct LoadFailure {
    message: String,
}

impl fmt::Display for LoadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LoadFailure {}

/// The per-call fuel budget was exhausted.
#[derive(Debug)]
struct FuelExhausted {
    function: String,
    limit: u64,
}

impl fmt::Display for FuelExhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly fuel exhausted while calling `{}`: execution exceeded the per-call fuel limit of {} units (wasm trap: all fuel consumed by WebAssembly)",
            self.function, self.limit
        )
    }
}

impl std::error::Error for FuelExhausted {}

/// The per-call wall-clock timeout elapsed.
#[derive(Debug)]
struct CallTimeout {
    function: String,
    timeout_ms: u64,
}

impl fmt::Display for CallTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly execution timed out while calling `{}`: the per-call timeout of {} ms elapsed",
            self.function, self.timeout_ms
        )
    }
}

impl std::error::Error for CallTimeout {}

/// The call was cancelled through `cancel(handle)`.
#[derive(Debug)]
struct CallCancelled {
    function: String,
}

impl fmt::Display for CallCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly execution was cancelled while calling `{}`",
            self.function
        )
    }
}

impl std::error::Error for CallCancelled {}

/// A wasm trap raised by the guest (other than fuel exhaustion / timeout / cancel).
#[derive(Debug)]
struct GuestTrap {
    function: String,
    trap: Trap,
    kind: &'static str,
}

impl fmt::Display for GuestTrap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly trap while calling `{}`: {}",
            self.function, self.trap
        )
    }
}

impl std::error::Error for GuestTrap {}

/// The guest exceeded its linear-memory (or table) budget.
#[derive(Debug)]
struct GuestMemoryLimit {
    function: String,
    detail: String,
}

impl fmt::Display for GuestMemoryLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly trap while calling `{}`: guest memory limit exceeded ({})",
            self.function, self.detail
        )
    }
}

impl std::error::Error for GuestMemoryLimit {}

/// A Java host callback threw an exception or could not be invoked.
#[derive(Debug)]
struct HostFailure {
    host_function: String,
    message: String,
}

impl fmt::Display for HostFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HostFailure {}

/// A host-function failure attributed to the exported guest function that was called.
#[derive(Debug)]
struct HostCallFailed {
    function: String,
    host_function: String,
    message: String,
}

impl fmt::Display for HostCallFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed while calling exported function `{}`: {}",
            self.function, self.message
        )
    }
}

impl std::error::Error for HostCallFailed {}

fn load_failure(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(LoadFailure {
        message: message.into(),
    })
}

// ---------------------------------------------------------------------------
// WasmInstance
// ---------------------------------------------------------------------------

/// A compiled, instantiated and fuel-enabled WebAssembly module.
struct WasmInstance {
    store: Store<StoreData>,
    instance: Instance,
    /// Fuel budget refilled before each call (configured per module from Java).
    fuel_limit: u64,
    /// Wall-clock timeout per call in milliseconds; `0` disables the timeout.
    timeout_ms: u64,
    /// Sorted names of every export of the module, for `hasExport` introspection.
    export_names: Vec<String>,
}

impl WasmInstance {
    /// Resets fuel, deadline and (optionally) the cancellation flag before a call.
    ///
    /// `reset_cancel` is `true` at the start of a host-to-guest call and `false` for
    /// the second phase of a byte-buffer call, so a cancel request issued while the
    /// allocator runs is not forgotten.
    fn prepare_call(&mut self, reset_cancel: bool) -> Result<()> {
        let timeout = if self.timeout_ms == 0 {
            None
        } else {
            Some(Duration::from_millis(self.timeout_ms))
        };
        let data = self.store.data_mut();
        if reset_cancel {
            data.cancel_flag.store(false, Ordering::SeqCst);
        }
        data.deadline = timeout.map(|duration| Instant::now() + duration);
        data.interrupt_reason = None;
        // The epoch deadline callback re-arms the deadline every tick, so timeouts and
        // cancellation requests are honoured even though they are only evaluated while
        // the guest is running.
        self.store.set_epoch_deadline(1);
        from_wasmtime(self.store.set_fuel(self.fuel_limit))
            .context("failed to reset fuel for the next call")
    }

    /// Returns the module's exported linear memory named `memory`.
    fn memory(&mut self) -> Result<Memory> {
        self.instance
            .get_memory(&mut self.store, "memory")
            .ok_or_else(|| anyhow!("module does not export a linear memory named `memory`"))
    }

    /// Calls an exported function with signature `(i32, i32) -> i32`.
    fn call_int(&mut self, func_name: &str, a: i32, b: i32) -> Result<i32> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(i32, i32), i32>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (i32, i32) -> i32")
        })?;
        match from_wasmtime(func.call(&mut self.store, (a, b))) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `() -> ()`.
    fn call_void(&mut self, func_name: &str) -> Result<()> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(), ()>(&mut self.store, func_name),
        )
        .with_context(|| format!("failed to resolve export `{func_name}` with signature () -> ()"))?;
        match from_wasmtime(func.call(&mut self.store, ())) {
            Ok(()) => Ok(()),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `() -> i32`.
    fn call_int0(&mut self, func_name: &str) -> Result<i32> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(), i32>(&mut self.store, func_name),
        )
        .with_context(|| format!("failed to resolve export `{func_name}` with signature () -> i32"))?;
        match from_wasmtime(func.call(&mut self.store, ())) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `(i32) -> i32`.
    fn call_int1(&mut self, func_name: &str, a: i32) -> Result<i32> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<i32, i32>(&mut self.store, func_name),
        )
        .with_context(|| format!("failed to resolve export `{func_name}` with signature (i32) -> i32"))?;
        match from_wasmtime(func.call(&mut self.store, a)) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `(i64, i64) -> i64`.
    fn call_long(&mut self, func_name: &str, a: i64, b: i64) -> Result<i64> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(i64, i64), i64>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (i64, i64) -> i64")
        })?;
        match from_wasmtime(func.call(&mut self.store, (a, b))) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `(f64, f64) -> f64`.
    fn call_double(&mut self, func_name: &str, a: f64, b: f64) -> Result<f64> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(f64, f64), f64>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (f64, f64) -> f64")
        })?;
        match from_wasmtime(func.call(&mut self.store, (a, b))) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported byte-buffer function.
    ///
    /// # Byte-buffer ABI
    ///
    /// * The module exports linear memory as `memory`.
    /// * For non-empty input the module exports `wasmcore_alloc(len: i32) -> i32`, which
    ///   returns a pointer to `len` writable bytes. The host copies the input there.
    /// * The target export has signature `(ptr: i32, len: i32) -> i64` and returns a
    ///   packed buffer descriptor: `(ptr as u32 as u64) << 32 | (len as u32 as u64)`.
    ///   The output bytes must stay valid in linear memory until the next call; the
    ///   host copies them out before returning.
    ///
    /// Both pointers are treated as unsigned 32-bit offsets into linear memory and are
    /// bounds-checked by the host before any access.
    fn call_bytes(&mut self, func_name: &str, input: &[u8]) -> Result<Vec<u8>> {
        let (output_ptr, output_len) = self.invoke_bytes(func_name, input)?;
        if output_len == 0 {
            return Ok(Vec::new());
        }
        let memory = self.memory()?;
        let data = memory.data(&self.store);
        Ok(data[output_ptr..output_ptr + output_len].to_vec())
    }

    /// Same guest ABI as [`Self::call_bytes`], but copies the output straight into
    /// `output` and returns the number of bytes written.
    ///
    /// Fails if the guest's result does not fit in `output`.
    fn call_bytes_into(
        &mut self,
        func_name: &str,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize> {
        let (output_ptr, output_len) = self.invoke_bytes(func_name, input)?;
        if output_len == 0 {
            return Ok(0);
        }
        if output_len > output.len() {
            bail!(
                "output buffer is too small: module returned {output_len} bytes but the destination buffer has room for {}",
                output.len()
            );
        }
        let memory = self.memory()?;
        let data = memory.data(&self.store);
        output[..output_len].copy_from_slice(&data[output_ptr..output_ptr + output_len]);
        Ok(output_len)
    }

    /// Runs the guest byte-buffer export and returns the validated `(ptr, len)` of its
    /// output region inside linear memory.
    fn invoke_bytes(&mut self, func_name: &str, input: &[u8]) -> Result<(usize, usize)> {
        let input_len = i32::try_from(input.len())
            .context("input buffer is too large for a WebAssembly i32 length")?;

        let memory = self.memory()?;
        let input_ptr: i32 = if input.is_empty() {
            0
        } else {
            self.prepare_call(false)?;
            let alloc = from_wasmtime(
                self.instance
                    .get_typed_func::<i32, i32>(&mut self.store, "wasmcore_alloc"),
            )
            .context(
                "module does not export `wasmcore_alloc(i32) -> i32`, which is required to pass non-empty input bytes",
            )?;
            let ptr = match from_wasmtime(alloc.call(&mut self.store, input_len)) {
                Ok(ptr) => ptr,
                Err(error) => return Err(self.classify_call_error("wasmcore_alloc", error)),
            };

            let start = ptr as u32 as usize;
            let end = start
                .checked_add(input.len())
                .context("input buffer address overflow")?;
            let data = memory.data_mut(&mut self.store);
            let memory_len = data.len();
            let destination = data.get_mut(start..end).ok_or_else(|| {
                anyhow!(
                    "`wasmcore_alloc({input_len})` returned an out-of-bounds pointer {start} (linear memory is {memory_len} bytes)"
                )
            })?;
            destination.copy_from_slice(input);
            ptr
        };

        // Give the guest function the full per-call budget, independent of how much
        // fuel and time the allocation helper consumed.
        self.prepare_call(false)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(i32, i32), i64>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (i32, i32) -> i64")
        })?;
        let packed = match from_wasmtime(func.call(&mut self.store, (input_ptr, input_len))) {
            Ok(packed) => packed,
            Err(error) => return Err(self.classify_call_error(func_name, error)),
        };

        let (output_ptr, output_len) = unpack_buffer(packed);
        if output_len == 0 {
            return Ok((0, 0));
        }

        let data = memory.data(&self.store);
        let end = output_ptr
            .checked_add(output_len)
            .context("output buffer address overflow")?;
        if end > data.len() {
            bail!(
                "module returned an out-of-bounds output buffer (ptr={output_ptr}, len={output_len}, linear memory is {} bytes)",
                data.len()
            );
        }
        Ok((output_ptr, output_len))
    }

    /// Returns whether the module exports a function or other item with this name.
    fn has_export(&self, name: &str) -> bool {
        self.export_names.iter().any(|export| export == name)
    }

    /// Returns the current size of the exported linear memory, in bytes.
    fn memory_size(&mut self) -> Result<u64> {
        let memory = self.memory()?;
        Ok(memory.data(&self.store).len() as u64)
    }

    /// Copies `length` bytes starting at the wasm pointer `offset` out of linear memory.
    ///
    /// `offset` is interpreted as an unsigned 32-bit wasm address (like guest pointers),
    /// so values above 2 GiB may be negative as Java `int`s.
    fn read_memory(&mut self, offset: i32, length: i32) -> Result<Vec<u8>> {
        let length = usize::try_from(length)
            .map_err(|_| anyhow!("read length must not be negative, got {length}"))?;
        let start = offset as u32 as usize;
        let end = start
            .checked_add(length)
            .context("memory read range overflow")?;
        let memory = self.memory()?;
        let data = memory.data(&self.store);
        let slice = data.get(start..end).ok_or_else(|| {
            anyhow!(
                "memory range {start}..{end} is out of bounds (linear memory is {} bytes)",
                data.len()
            )
        })?;
        Ok(slice.to_vec())
    }

    /// Copies `data` into linear memory starting at the wasm pointer `offset`.
    fn write_memory(&mut self, offset: i32, data: &[u8]) -> Result<()> {
        let start = offset as u32 as usize;
        let end = start
            .checked_add(data.len())
            .context("memory write range overflow")?;
        let memory = self.memory()?;
        let memory_data = memory.data_mut(&mut self.store);
        let memory_len = memory_data.len();
        let destination = memory_data.get_mut(start..end).ok_or_else(|| {
            anyhow!(
                "memory range {start}..{end} is out of bounds (linear memory is {memory_len} bytes)"
            )
        })?;
        destination.copy_from_slice(data);
        Ok(())
    }

    /// Calls the guest's `wasmcore_alloc(size) -> ptr` allocator and returns its result.
    fn allocate(&mut self, size: i32) -> Result<i32> {
        if size < 0 {
            bail!("allocation size must not be negative, got {size}");
        }
        self.prepare_call(true)?;
        let alloc = from_wasmtime(
            self.instance
                .get_typed_func::<i32, i32>(&mut self.store, "wasmcore_alloc"),
        )
        .context(
            "module does not export `wasmcore_alloc(i32) -> i32`, which is required for `allocate`",
        )?;
        match from_wasmtime(alloc.call(&mut self.store, size)) {
            Ok(ptr) => Ok(ptr),
            Err(error) => Err(self.classify_call_error("wasmcore_alloc", error)),
        }
    }

    /// Classifies a failing guest call into one of the structured failure markers.
    fn classify_call_error(&self, func_name: &str, error: anyhow::Error) -> anyhow::Error {
        // 1. Interruptions requested by the epoch deadline callback (timeout / cancel).
        match self.store.data().interrupt_reason {
            Some(InterruptReason::Timeout) => {
                return anyhow::Error::new(CallTimeout {
                    function: func_name.to_owned(),
                    timeout_ms: self.timeout_ms,
                });
            }
            Some(InterruptReason::Cancelled) => {
                return anyhow::Error::new(CallCancelled {
                    function: func_name.to_owned(),
                });
            }
            None => {}
        }

        // 2. Traps reported by Wasmtime.
        if let Some(trap) = error.downcast_ref::<Trap>().copied() {
            if trap == Trap::OutOfFuel {
                return anyhow::Error::new(FuelExhausted {
                    function: func_name.to_owned(),
                    limit: self.fuel_limit,
                });
            }
            return anyhow::Error::new(GuestTrap {
                function: func_name.to_owned(),
                trap,
                kind: trap_kind(trap),
            });
        }

        // 3. Host-function failures bubbled up from `invoke_java_host`.
        if let Some(host) = error.downcast_ref::<HostFailure>() {
            return anyhow::Error::new(HostCallFailed {
                function: func_name.to_owned(),
                host_function: host.host_function.clone(),
                message: host.message.clone(),
            });
        }

        // 4. Resource-limit failures (e.g. a trapping `memory.grow`) are plain errors.
        let rendered = format!("{error:#}");
        if looks_like_resource_limit(&rendered) {
            return anyhow::Error::new(GuestMemoryLimit {
                function: func_name.to_owned(),
                detail: rendered,
            });
        }

        error.context(format!("failed while calling exported function `{func_name}`"))
    }
}

/// Decodes a buffer descriptor packed by the guest as `(ptr << 32) | len`.
fn unpack_buffer(packed: i64) -> (usize, usize) {
    let bits = packed as u64;
    let ptr = (bits >> 32) as u32 as usize;
    let len = (bits & 0xFFFF_FFFF) as u32 as usize;
    (ptr, len)
}

/// Maps a Wasmtime trap to the wire name of `WasmTrapException.TrapKind`.
fn trap_kind(trap: Trap) -> &'static str {
    match trap {
        Trap::UnreachableCodeReached => "UNREACHABLE",
        Trap::IntegerDivisionByZero => "INTEGER_DIVIDE_BY_ZERO",
        Trap::IntegerOverflow => "INTEGER_OVERFLOW",
        Trap::BadConversionToInteger => "INVALID_CONVERSION",
        Trap::MemoryOutOfBounds => "OUT_OF_BOUNDS_MEMORY",
        Trap::TableOutOfBounds => "OUT_OF_BOUNDS_TABLE",
        Trap::IndirectCallToNull => "UNINITIALIZED_ELEMENT",
        Trap::BadSignature => "INDIRECT_CALL_TYPE_MISMATCH",
        Trap::StackOverflow => "STACK_EXHAUSTED",
        Trap::HeapMisaligned => "UNALIGNED_ATOMIC",
        Trap::OutOfFuel => "FUEL_EXHAUSTED",
        Trap::AllocationTooLarge => "OUT_OF_MEMORY",
        _ => "OTHER",
    }
}

/// Heuristic used to recognise Wasmtime's resource-limiter failures, which are not
/// represented by a dedicated `Trap` variant.
fn looks_like_resource_limit(rendered: &str) -> bool {
    let lower = rendered.to_ascii_lowercase();
    lower.contains("memory limit")
        || lower.contains("exceeds memory")
        || lower.contains("memory growth")
        || lower.contains("growing memory")
        || lower.contains("growing table")
        || lower.contains("forcing trap when growing")
        || lower.contains("out of memory")
        || lower.contains("resource limit")
        || lower.contains("allocation size too large")
        || lower.contains("table limit")
        || lower.contains("exceeds table")
}

// ---------------------------------------------------------------------------
// Engine, JVM, linker and instantiation
// ---------------------------------------------------------------------------

/// Converts Wasmtime's own error type into [`anyhow::Error`].
///
/// Wasmtime 52 uses its own `wasmtime::Error` instead of `anyhow::Error`. The
/// conversion preserves the original error value, so traps and host-failure markers can
/// still be recovered later with `downcast_ref`.
fn from_wasmtime<T>(result: wasmtime::Result<T>) -> Result<T> {
    result.map_err(anyhow::Error::from)
}

/// Returns the process-wide Wasmtime engine, creating it (and starting the epoch ticker)
/// on first use.
fn engine() -> Result<&'static Engine> {
    if let Some(engine) = ENGINE.get() {
        return Ok(engine);
    }
    let mut config = Config::new();
    // Fuel metering bounds executed instructions; epoch interruption bounds wall-clock
    // time and supports cancellation. Both turn runaway guests into catchable traps.
    config.consume_fuel(true);
    config.epoch_interruption(true);
    let created =
        from_wasmtime(Engine::new(&config)).context("failed to create the Wasmtime engine")?;
    // If another thread won the race to initialize, its engine is kept and ours is
    // dropped; both are equivalent.
    let _ = ENGINE.set(created);
    let engine = ENGINE
        .get()
        .ok_or_else(|| anyhow!("Wasmtime engine was not initialized"))?;

    // One tiny background thread advances the epoch every EPOCH_TICK for the lifetime
    // of the process; the stores' deadline callbacks do the actual timeout/cancel logic.
    EPOCH_TICKER.get_or_init(|| {
        let ticker_engine = engine.clone();
        let spawned = std::thread::Builder::new()
            .name("wasmcore-epoch".to_owned())
            .spawn(move || loop {
                std::thread::sleep(EPOCH_TICK);
                ticker_engine.increment_epoch();
            });
        if let Err(error) = spawned {
            eprintln!("[wasmcore] failed to start the epoch ticker thread: {error}");
        }
    });

    Ok(engine)
}

/// Returns the process-wide JVM handle, capturing it from `env` on first use.
fn java_vm(env: &mut JNIEnv) -> Result<&'static JavaVM> {
    if let Some(vm) = JAVA_VM.get() {
        return Ok(vm);
    }
    let created = env
        .get_java_vm()
        .context("failed to obtain the JavaVM handle")?;
    let _ = JAVA_VM.set(created);
    JAVA_VM
        .get()
        .ok_or_else(|| anyhow!("JavaVM handle was not initialized"))
}

/// Builds the [`Linker`] used to instantiate a module.
///
/// Registers every Java host callback as an `(i32, i32) -> i32` function under its
/// declared import name. **Extension point:** WASI or other native host APIs would be
/// registered here as well.
fn build_linker(engine: &Engine, host_functions: &[HostFunctionSpec]) -> Result<Linker<StoreData>> {
    let mut linker: Linker<StoreData> = Linker::new(engine);
    for spec in host_functions {
        let qualified_name = format!("{}.{}", spec.module, spec.name);
        let callback = spec.callback.clone();
        let name_for_closure = qualified_name.clone();
        let registered = linker.func_wrap(
            &spec.module,
            &spec.name,
            move |_caller: Caller<'_, StoreData>, a: i32, b: i32| -> wasmtime::Result<i32> {
                invoke_java_host(&callback, &name_for_closure, a, b)
            },
        );
        if let Err(error) = registered {
            return Err(load_failure(format!(
                "failed to register host function `{qualified_name}`: {:#}",
                anyhow::Error::from(error)
            )));
        }
    }
    Ok(linker)
}

/// Invokes a Java host callback from inside a wasm call.
///
/// The current thread is already attached to the JVM (it entered through a native
/// method), so `attach_current_thread` is cheap and does not detach on drop. Any Java
/// exception is captured, cleared, and returned as a [`HostFailure`] inside a Wasmtime
/// error so it traps the guest call and is reported as `WasmHostException`.
fn invoke_java_host(
    callback: &GlobalRef,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<i32> {
    let failed = |message: String| -> wasmtime::Error {
        wasmtime::Error::new(HostFailure {
            host_function: qualified_name.to_owned(),
            message,
        })
    };
    let java_vm = JAVA_VM.get().ok_or_else(|| {
        failed(format!(
            "host function `{qualified_name}` cannot run because the JVM handle is not initialized"
        ))
    })?;
    let mut env = java_vm.attach_current_thread().map_err(|error| {
        failed(format!(
            "host function `{qualified_name}` failed to attach to the JVM: {error}"
        ))
    })?;

    let args = [JValue::Int(a), JValue::Int(b)];
    match env.call_method(callback.as_obj(), "invoke", "(II)I", &args) {
        Ok(value) => value.i().map_err(|error| {
            failed(format!(
                "host function `{qualified_name}` returned an unexpected value: {error}"
            ))
        }),
        Err(error) => {
            if env.exception_check().unwrap_or(false) {
                let description = take_pending_exception(&mut env);
                Err(failed(format!(
                    "host function `{qualified_name}` threw {description}"
                )))
            } else {
                Err(failed(format!(
                    "host function `{qualified_name}` failed: {error}"
                )))
            }
        }
    }
}

/// Clears the pending Java exception and returns a readable `toString()` description.
fn take_pending_exception(env: &mut JNIEnv) -> String {
    let throwable = match env.exception_occurred() {
        Ok(throwable) => throwable,
        Err(error) => {
            let _ = env.exception_clear();
            return format!("a Java exception (could not be read: {error})");
        }
    };
    let _ = env.exception_clear();

    let formatted: Option<String> = env
        .call_method(&throwable, "toString", "()Ljava/lang/String;", &[])
        .ok()
        .and_then(|value| value.l().ok())
        .and_then(|object| {
            let string = JString::from(object);
            env.get_string(&string).ok().map(|text| text.into())
        });
    match formatted {
        Some(description) if !description.is_empty() => description,
        _ => "a Java exception (no description)".to_owned(),
    }
}

/// Compiles `wasm_bytes` into a reusable Wasmtime [`Module`].
///
/// `max_module_bytes` bounds the size of the input accepted for compilation, which also
/// bounds the host CPU and memory spent compiling (compilation itself is not covered by
/// fuel or epoch interruption).
fn compile_module(engine: &Engine, wasm_bytes: &[u8], max_module_bytes: usize) -> Result<Module> {
    if max_module_bytes == 0 {
        return Err(load_failure("maxModuleBytes must be greater than zero"));
    }
    if wasm_bytes.len() > max_module_bytes {
        return Err(load_failure(format!(
            "module is too large: {} bytes exceeds the configured limit of {} bytes",
            wasm_bytes.len(),
            max_module_bytes
        )));
    }
    from_wasmtime(Module::new(engine, wasm_bytes))
        .map_err(|error| load_failure(format!("failed to compile WebAssembly module: {error:#}")))
}

/// Creates a fresh store and instantiates `module` in it.
///
/// The module's `start` function (if any) runs during instantiation and is covered by
/// the initial fuel budget, memory limit and timeout. No lock is taken here, so
/// compilation never blocks calls to other modules.
fn instantiate_module(
    engine: &Engine,
    module: &Module,
    fuel_limit: u64,
    timeout_ms: u64,
    memory_limit_bytes: usize,
    host_functions: &[HostFunctionSpec],
    cancel_flag: Arc<AtomicBool>,
) -> Result<WasmInstance> {
    if fuel_limit == 0 {
        return Err(load_failure("fuelLimit must be greater than zero"));
    }
    if memory_limit_bytes == 0 || memory_limit_bytes as u64 > MAX_MEMORY_LIMIT_BYTES {
        return Err(load_failure(format!(
            "memoryLimitBytes must be between 1 and {MAX_MEMORY_LIMIT_BYTES}, got {memory_limit_bytes}"
        )));
    }

    let mut store = Store::new(engine, build_store_data(memory_limit_bytes, cancel_flag));
    store.limiter(|data| &mut data.limits);
    // Called every tick during guest execution: enforce the wall-clock deadline and the
    // cancellation flag, otherwise re-arm the deadline for one more tick.
    store.epoch_deadline_callback(|mut state| {
        let data = state.data_mut();
        if data.cancel_flag.load(Ordering::Relaxed) {
            data.interrupt_reason = Some(InterruptReason::Cancelled);
            return Ok(UpdateDeadline::Interrupt);
        }
        if let Some(deadline) = data.deadline {
            if Instant::now() >= deadline {
                data.interrupt_reason = Some(InterruptReason::Timeout);
                return Ok(UpdateDeadline::Interrupt);
            }
        }
        Ok(UpdateDeadline::Continue(1))
    });
    from_wasmtime(store.set_fuel(fuel_limit))
        .map_err(|error| load_failure(format!("failed to set the initial fuel budget: {error:#}")))?;
    store.data_mut().deadline = if timeout_ms == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(timeout_ms))
    };
    store.set_epoch_deadline(1);

    let linker = build_linker(engine, host_functions)?;
    let instance = from_wasmtime(linker.instantiate(&mut store, module)).map_err(|error| {
        load_failure(format!(
            "failed to instantiate WebAssembly module: {error:#}"
        ))
    })?;

    let mut export_names: Vec<String> = module
        .exports()
        .map(|export| export.name().to_owned())
        .collect();
    export_names.sort();
    Ok(WasmInstance {
        store,
        instance,
        fuel_limit,
        timeout_ms,
        export_names,
    })
}

// ---------------------------------------------------------------------------
// Handle table (handle -> Arc<InstanceSlot>)
// ---------------------------------------------------------------------------

fn instances() -> &'static RwLock<HashMap<i64, Arc<InstanceSlot>>> {
    INSTANCES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Locks the handle table for reading, recovering from poisoning.
///
/// A panic while a lock is held poisons it; we never want one failed call to
/// permanently disable the runtime, so poisoned guards are recovered instead of
/// panicking.
fn read_instances() -> RwLockReadGuard<'static, HashMap<i64, Arc<InstanceSlot>>> {
    instances()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_instances() -> RwLockWriteGuard<'static, HashMap<i64, Arc<InstanceSlot>>> {
    instances()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_instance(slot: &Mutex<WasmInstance>) -> MutexGuard<'_, WasmInstance> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Looks up the slot for `handle`, holding the map lock only for the lookup itself.
fn lookup_slot(handle: i64) -> Result<Arc<InstanceSlot>> {
    read_instances()
        .get(&handle)
        .cloned()
        .ok_or_else(|| anyhow!("unknown or already unloaded module handle: {handle}"))
}

/// Runs `body` against the instance behind `handle`.
///
/// The map lock is released before the instance mutex is taken, so a long call on one
/// module never delays `load`, `unload` or calls on other modules. Calls on the same
/// module are still serialized by the instance mutex.
fn with_instance<T>(handle: i64, body: impl FnOnce(&mut WasmInstance) -> Result<T>) -> Result<T> {
    let slot = lookup_slot(handle)?;
    let mut instance = lock_instance(&slot.instance);
    body(&mut instance)
}

/// Inserts a freshly instantiated module into the handle table and returns its handle.
fn store_instance(instance: WasmInstance, cancel_flag: Arc<AtomicBool>) -> i64 {
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let slot = Arc::new(InstanceSlot {
        instance: Mutex::new(instance),
        cancel_flag,
    });
    write_instances().insert(handle, slot);
    handle
}

/// Compiles and instantiates `wasm_bytes`, stores it and returns a fresh handle.
fn load_impl(
    wasm_bytes: &[u8],
    fuel_limit: u64,
    timeout_ms: u64,
    memory_limit_bytes: usize,
    max_module_bytes: usize,
    host_functions: &[HostFunctionSpec],
) -> Result<i64> {
    let engine = engine()?;
    let module = compile_module(engine, wasm_bytes, max_module_bytes)?;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let instance = instantiate_module(
        engine,
        &module,
        fuel_limit,
        timeout_ms,
        memory_limit_bytes,
        host_functions,
        cancel_flag.clone(),
    )?;
    Ok(store_instance(instance, cancel_flag))
}

/// Atomically replaces the instance behind `handle` with a freshly compiled one.
///
/// Returns `Ok(false)` if the handle is not (or no longer) loaded. Compilation errors
/// are returned as `Err` and leave the existing instance running and untouched.
fn reload_impl(
    handle: i64,
    wasm_bytes: &[u8],
    fuel_limit: u64,
    timeout_ms: u64,
    memory_limit_bytes: usize,
    max_module_bytes: usize,
    host_functions: &[HostFunctionSpec],
) -> Result<bool> {
    if handle == INVALID_HANDLE {
        bail!("invalid module handle: {handle}");
    }

    // Cheap existence check first so we do not compile for a handle that is gone.
    let slot = {
        let map = read_instances();
        match map.get(&handle) {
            Some(slot) => slot.clone(),
            None => return Ok(false),
        }
    };

    // Compile and instantiate outside every lock: the old instance keeps serving calls
    // meanwhile. The replacement shares the slot's cancellation flag so `cancel(handle)`
    // keeps working across the swap.
    let engine = engine()?;
    let module = compile_module(engine, wasm_bytes, max_module_bytes)?;
    let replacement = instantiate_module(
        engine,
        &module,
        fuel_limit,
        timeout_ms,
        memory_limit_bytes,
        host_functions,
        slot.cancel_flag.clone(),
    )?;

    // Wait for any in-flight call on this module to finish (no map lock is held while
    // waiting, so calls on other modules and nested host calls are never blocked).
    let mut instance = lock_instance(&slot.instance);

    // While holding the instance lock, take the map read lock to make the final
    // "still the same slot?" check and the swap atomic with respect to `unload`.
    let map = read_instances();
    let still_loaded = map
        .get(&handle)
        .is_some_and(|current| Arc::ptr_eq(current, &slot));
    if !still_loaded {
        // Unloaded (or replaced) while the replacement was compiling; drop it.
        return Ok(false);
    }
    let previous = std::mem::replace(&mut *instance, replacement);
    drop(map);
    drop(instance);
    drop(previous);
    Ok(true)
}

/// Removes `handle` from the table and drops its instance.
///
/// If a call is still in flight, the instance is dropped as soon as that call finishes.
/// Unloading an unknown or already-unloaded handle is a no-op.
fn unload_impl(handle: i64) {
    let removed = { write_instances().remove(&handle) };
    drop(removed);
}

/// Requests cancellation of the call currently running on `handle` (if any).
///
/// The epoch callback notices the flag within about [`EPOCH_TICK`] and interrupts the
/// guest with [`CallCancelled`]. The flag is reset at the start of the next call.
/// Returns `false` if the handle is not loaded.
fn cancel_impl(handle: i64) -> bool {
    let slot = read_instances().get(&handle).cloned();
    match slot {
        Some(slot) => {
            slot.cancel_flag.store(true, Ordering::SeqCst);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Compiled modules (compile once, instantiate many times)
// ---------------------------------------------------------------------------

fn compiled_modules() -> &'static RwLock<HashMap<i64, Arc<Module>>> {
    COMPILED_MODULES.get_or_init(|| RwLock::new(HashMap::new()))
}

fn read_compiled_modules() -> RwLockReadGuard<'static, HashMap<i64, Arc<Module>>> {
    compiled_modules()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_compiled_modules() -> RwLockWriteGuard<'static, HashMap<i64, Arc<Module>>> {
    compiled_modules()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Compiles `wasm_bytes` once and stores the reusable [`Module`] under a fresh handle.
fn compile_impl(wasm_bytes: &[u8], max_module_bytes: usize) -> Result<i64> {
    let module = compile_module(engine()?, wasm_bytes, max_module_bytes)?;
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    write_compiled_modules().insert(handle, Arc::new(module));
    Ok(handle)
}

/// Instantiates a fresh, independent instance from a compiled-module handle.
fn instantiate_compiled_impl(
    compiled_handle: i64,
    fuel_limit: u64,
    timeout_ms: u64,
    memory_limit_bytes: usize,
    host_functions: &[HostFunctionSpec],
) -> Result<i64> {
    let module = read_compiled_modules()
        .get(&compiled_handle)
        .cloned()
        .ok_or_else(|| {
            anyhow!("unknown or already released compiled module handle: {compiled_handle}")
        })?;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let instance = instantiate_module(
        engine()?,
        &module,
        fuel_limit,
        timeout_ms,
        memory_limit_bytes,
        host_functions,
        cancel_flag.clone(),
    )?;
    Ok(store_instance(instance, cancel_flag))
}

/// Releases a compiled-module handle. Instances already created from it keep working.
fn release_compiled_impl(compiled_handle: i64) {
    let removed = { write_compiled_modules().remove(&compiled_handle) };
    drop(removed);
}

// ---------------------------------------------------------------------------
// Instance operation wrappers
// ---------------------------------------------------------------------------

fn call_void_impl(handle: i64, func_name: &str) -> Result<()> {
    with_instance(handle, |instance| instance.call_void(func_name))
}

fn call_int0_impl(handle: i64, func_name: &str) -> Result<i32> {
    with_instance(handle, |instance| instance.call_int0(func_name))
}

fn call_int1_impl(handle: i64, func_name: &str, a: i32) -> Result<i32> {
    with_instance(handle, |instance| instance.call_int1(func_name, a))
}

fn call_int_impl(handle: i64, func_name: &str, a: i32, b: i32) -> Result<i32> {
    with_instance(handle, |instance| instance.call_int(func_name, a, b))
}

fn call_long_impl(handle: i64, func_name: &str, a: i64, b: i64) -> Result<i64> {
    with_instance(handle, |instance| instance.call_long(func_name, a, b))
}

fn call_double_impl(handle: i64, func_name: &str, a: f64, b: f64) -> Result<f64> {
    with_instance(handle, |instance| instance.call_double(func_name, a, b))
}

fn call_bytes_impl(handle: i64, func_name: &str, input: &[u8]) -> Result<Vec<u8>> {
    with_instance(handle, |instance| instance.call_bytes(func_name, input))
}

fn has_export_impl(handle: i64, name: &str) -> Result<bool> {
    with_instance(handle, |instance| Ok(instance.has_export(name)))
}

fn read_memory_impl(handle: i64, offset: i32, length: i32) -> Result<Vec<u8>> {
    with_instance(handle, |instance| instance.read_memory(offset, length))
}

fn write_memory_impl(handle: i64, offset: i32, data: &[u8]) -> Result<()> {
    with_instance(handle, |instance| instance.write_memory(offset, data))
}

fn memory_size_impl(handle: i64) -> Result<u64> {
    with_instance(handle, |instance| instance.memory_size())
}

fn allocate_impl(handle: i64, size: i32) -> Result<i32> {
    with_instance(handle, |instance| instance.allocate(size))
}

// ---------------------------------------------------------------------------
// Error and panic handling
// ---------------------------------------------------------------------------

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

/// Clears any pending JVM exception and throws a freshly constructed one.
fn throw_new_object(env: &mut JNIEnv, class_name: &str, signature: &str, args: &[JValue]) -> Result<()> {
    let class = env.find_class(class_name)?;
    let object = env.new_object(class, signature, args)?;
    Ok(env.throw(JThrowable::from(object))?)
}

fn throw_with_one_string(env: &mut JNIEnv, class_name: &str, message: &str) -> Result<()> {
    let message_string = env.new_string(message)?;
    throw_new_object(
        env,
        class_name,
        "(Ljava/lang/String;)V",
        &[JValue::Object(&message_string)],
    )
}

fn throw_with_two_strings(
    env: &mut JNIEnv,
    class_name: &str,
    signature: &str,
    first: &str,
    second: &str,
) -> Result<()> {
    let first_string = env.new_string(first)?;
    let second_string = env.new_string(second)?;
    throw_new_object(
        env,
        class_name,
        signature,
        &[JValue::Object(&first_string), JValue::Object(&second_string)],
    )
}

fn throw_with_three_strings(
    env: &mut JNIEnv,
    class_name: &str,
    signature: &str,
    first: &str,
    second: &str,
    third: &str,
) -> Result<()> {
    let first_string = env.new_string(first)?;
    let second_string = env.new_string(second)?;
    let third_string = env.new_string(third)?;
    throw_new_object(
        env,
        class_name,
        signature,
        &[
            JValue::Object(&first_string),
            JValue::Object(&second_string),
            JValue::Object(&third_string),
        ],
    )
}

fn throw_with_strings_and_long(
    env: &mut JNIEnv,
    class_name: &str,
    signature: &str,
    message: &str,
    function: &str,
    value: jlong,
) -> Result<()> {
    let message_string = env.new_string(message)?;
    let function_string = env.new_string(function)?;
    throw_new_object(
        env,
        class_name,
        signature,
        &[
            JValue::Object(&message_string),
            JValue::Object(&function_string),
            JValue::Long(value),
        ],
    )
}

/// Throws the most specific Java exception for `error`.
///
/// Falls back to `WasmExecutionException(message)` if a typed exception cannot be
/// constructed (for example because the native library is driven without the Java
/// library on the classpath).
fn throw_failure(env: &mut JNIEnv, error: &anyhow::Error) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    let message = format!("{error:#}");

    let thrown = if let Some(fuel) = error.downcast_ref::<FuelExhausted>() {
        throw_with_strings_and_long(
            env,
            FUEL_EXCEPTION_CLASS,
            "(Ljava/lang/String;Ljava/lang/String;J)V",
            &message,
            &fuel.function,
            jlong::try_from(fuel.limit).unwrap_or(jlong::MAX),
        )
    } else if let Some(timeout) = error.downcast_ref::<CallTimeout>() {
        throw_with_strings_and_long(
            env,
            TIMEOUT_EXCEPTION_CLASS,
            "(Ljava/lang/String;Ljava/lang/String;J)V",
            &message,
            &timeout.function,
            jlong::try_from(timeout.timeout_ms).unwrap_or(jlong::MAX),
        )
    } else if let Some(cancelled) = error.downcast_ref::<CallCancelled>() {
        throw_with_two_strings(
            env,
            CANCELLED_EXCEPTION_CLASS,
            "(Ljava/lang/String;Ljava/lang/String;)V",
            &message,
            &cancelled.function,
        )
    } else if let Some(host) = error.downcast_ref::<HostCallFailed>() {
        throw_with_three_strings(
            env,
            HOST_EXCEPTION_CLASS,
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
            &message,
            &host.function,
            &host.host_function,
        )
    } else if let Some(trap) = error.downcast_ref::<GuestTrap>() {
        throw_with_three_strings(
            env,
            TRAP_EXCEPTION_CLASS,
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
            &message,
            &trap.function,
            trap.kind,
        )
    } else if let Some(limit) = error.downcast_ref::<GuestMemoryLimit>() {
        throw_with_three_strings(
            env,
            TRAP_EXCEPTION_CLASS,
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
            &message,
            &limit.function,
            "OUT_OF_MEMORY",
        )
    } else if error.downcast_ref::<LoadFailure>().is_some() {
        throw_with_one_string(env, LOAD_EXCEPTION_CLASS, &message)
    } else {
        throw_with_one_string(env, EXCEPTION_CLASS, &message)
    };

    if thrown.is_err() {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        eprintln!("[wasmcore] failed to construct a typed exception; falling back: {message}");
        if let Err(error) = env.throw_new(EXCEPTION_CLASS, &message) {
            eprintln!("[wasmcore] failed to throw {EXCEPTION_CLASS}: {error}");
            let _ = env.throw_new("java/lang/RuntimeException", &message);
        }
    }
}

/// Throws `dev.wasmcore.WasmExecutionException` for native-level failures (panics).
fn throw_wasm_exception(env: &mut JNIEnv, message: &str) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    if let Err(error) = env.throw_new(EXCEPTION_CLASS, message) {
        eprintln!(
            "[wasmcore] failed to throw {EXCEPTION_CLASS}: {error}; original message: {message}"
        );
        let _ = env.throw_new("java/lang/RuntimeException", message);
    }
}

/// Guards a native method body: converts errors into typed Java exceptions and panics
/// into `WasmExecutionException`, returning `on_error` instead of ever unwinding into
/// the JVM.
fn jni_guard<'local, T, F>(env: &mut JNIEnv<'local>, on_error: T, body: F) -> T
where
    F: FnOnce(&mut JNIEnv<'local>) -> Result<T>,
{
    match catch_unwind(AssertUnwindSafe(|| body(env))) {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            throw_failure(env, &error);
            on_error
        }
        Err(payload) => {
            let message = format!(
                "native panic in WasmCore runtime: {}",
                panic_message(payload.as_ref())
            );
            throw_wasm_exception(env, &message);
            on_error
        }
    }
}

// ---------------------------------------------------------------------------
// JNI argument helpers
// ---------------------------------------------------------------------------

fn read_bytes(env: &mut JNIEnv, array: &JByteArray) -> Result<Vec<u8>> {
    if array.is_null() {
        bail!("byte array argument must not be null");
    }
    // jni 0.21 hands back signed bytes; JNI `byte` and Rust `u8` share bit patterns.
    let signed = env
        .convert_byte_array(array)
        .context("failed to copy byte array from the JVM")?;
    Ok(signed.into_iter().map(|value| value as u8).collect())
}

fn read_string(env: &mut JNIEnv, value: &JString) -> Result<String> {
    if value.is_null() {
        bail!("string argument must not be null");
    }
    let java_string = env
        .get_string(value)
        .context("failed to copy string from the JVM")?;
    Ok(java_string.into())
}

fn parse_fuel_limit(fuel_limit: jlong) -> Result<u64> {
    u64::try_from(fuel_limit)
        .ok()
        .filter(|limit| *limit > 0)
        .ok_or_else(|| anyhow!("fuelLimit must be a positive number of fuel units, got {fuel_limit}"))
}

fn parse_timeout_millis(timeout_millis: jlong) -> Result<u64> {
    u64::try_from(timeout_millis)
        .map_err(|_| anyhow!("timeoutMillis must not be negative, got {timeout_millis}"))
}

fn parse_memory_limit(memory_limit_bytes: jlong) -> Result<usize> {
    let bytes = u64::try_from(memory_limit_bytes)
        .ok()
        .filter(|value| *value > 0 && *value <= MAX_MEMORY_LIMIT_BYTES)
        .ok_or_else(|| {
            anyhow!(
                "memoryLimitBytes must be between 1 and {MAX_MEMORY_LIMIT_BYTES}, got {memory_limit_bytes}"
            )
        })?;
    Ok(bytes as usize)
}

fn parse_max_module_bytes(max_module_bytes: jlong) -> Result<usize> {
    usize::try_from(max_module_bytes)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            anyhow!("maxModuleBytes must be a positive number of bytes, got {max_module_bytes}")
        })
}

fn read_string_element(
    env: &mut JNIEnv,
    array: &JObjectArray,
    index: jsize,
    array_name: &str,
) -> Result<String> {
    let element = env
        .get_object_array_element(array, index)
        .with_context(|| format!("failed to read {array_name}[{index}]"))?;
    if element.is_null() {
        bail!("{array_name}[{index}] must not be null");
    }
    let string = JString::from(element);
    let value = env
        .get_string(&string)
        .with_context(|| format!("failed to copy {array_name}[{index}] from the JVM"))?;
    Ok(value.into())
}

/// Reads the parallel `hostModules` / `hostNames` / `hostCallbacks` arrays into specs.
///
/// Each callback is pinned with a JNI global reference so it stays reachable for as long
/// as the linker closure (and therefore the module instance) can invoke it.
fn read_host_functions(
    env: &mut JNIEnv,
    modules: &JObjectArray,
    names: &JObjectArray,
    callbacks: &JObjectArray,
) -> Result<Vec<HostFunctionSpec>> {
    if modules.is_null() || names.is_null() || callbacks.is_null() {
        bail!(
            "hostModules, hostNames and hostCallbacks must not be null (pass empty arrays when there are no host functions)"
        );
    }
    let module_count = env
        .get_array_length(modules)
        .context("failed to read the hostModules length")? as usize;
    let name_count = env
        .get_array_length(names)
        .context("failed to read the hostNames length")? as usize;
    let callback_count = env
        .get_array_length(callbacks)
        .context("failed to read the hostCallbacks length")? as usize;
    if module_count != name_count || name_count != callback_count {
        bail!(
            "hostModules, hostNames and hostCallbacks must have the same length (got {module_count}, {name_count}, {callback_count})"
        );
    }

    let mut specs = Vec::with_capacity(module_count);
    for index in 0..module_count {
        let index = jsize::try_from(index).context("too many host functions")?;
        let module = read_string_element(env, modules, index, "hostModules")?;
        let name = read_string_element(env, names, index, "hostNames")?;
        let callback = env
            .get_object_array_element(callbacks, index)
            .with_context(|| format!("failed to read hostCallbacks[{index}]"))?;
        if callback.is_null() {
            bail!("hostCallbacks[{index}] must not be null");
        }
        let callback = env
            .new_global_ref(&callback)
            .with_context(|| {
                format!("failed to create a global reference for host function `{module}.{name}`")
            })?;
        specs.push(HostFunctionSpec {
            module,
            name,
            callback,
        });
    }
    Ok(specs)
}

fn direct_buffer_capacity(env: &JNIEnv, buffer: &JByteBuffer, label: &str) -> Result<usize> {
    if buffer.is_null() {
        bail!("{label} ByteBuffer must not be null");
    }
    env.get_direct_buffer_capacity(buffer).map_err(|_| {
        anyhow!("{label} ByteBuffer must be a direct buffer (allocate one with ByteBuffer.allocateDirect)")
    })
}

fn direct_buffer_address(env: &JNIEnv, buffer: &JByteBuffer, label: &str) -> Result<usize> {
    env.get_direct_buffer_address(buffer)
        .map(|address| address as usize)
        .map_err(|_| {
            anyhow!("{label} ByteBuffer must be a direct buffer (allocate one with ByteBuffer.allocateDirect)")
        })
}

fn buffer_region(label: &str, offset: jint, length: jint) -> Result<(usize, usize)> {
    let offset = usize::try_from(offset)
        .map_err(|_| anyhow!("{label} offset must not be negative, got {offset}"))?;
    let length = usize::try_from(length)
        .map_err(|_| anyhow!("{label} length must not be negative, got {length}"))?;
    Ok((offset, length))
}

/// Runs a byte-buffer export with the input read from and the output written to Java
/// direct `ByteBuffer`s, using only the addresses returned by JNI (no intermediate
/// `byte[]` copies).
#[allow(clippy::too_many_arguments)]
fn call_bytes_direct_impl(
    env: &mut JNIEnv,
    handle: i64,
    func_name: &str,
    input_buffer: &JByteBuffer,
    input_offset: jint,
    input_length: jint,
    output_buffer: &JByteBuffer,
    output_offset: jint,
    output_length: jint,
) -> Result<jint> {
    let (input_offset, input_length) = buffer_region("input", input_offset, input_length)?;
    let (output_offset, output_length) = buffer_region("output", output_offset, output_length)?;

    let input_capacity = direct_buffer_capacity(env, input_buffer, "input")?;
    let output_capacity = direct_buffer_capacity(env, output_buffer, "output")?;
    let input_end = input_offset
        .checked_add(input_length)
        .context("input buffer range overflow")?;
    if input_end > input_capacity {
        bail!(
            "input ByteBuffer range {input_offset}..{input_end} exceeds its capacity of {input_capacity} bytes"
        );
    }
    let output_end = output_offset
        .checked_add(output_length)
        .context("output buffer range overflow")?;
    if output_end > output_capacity {
        bail!(
            "output ByteBuffer range {output_offset}..{output_end} exceeds its capacity of {output_capacity} bytes"
        );
    }

    // A zero-length region never dereferences the pointer, which also keeps
    // zero-capacity direct buffers (whose address may be null) working.
    let input_address = if input_length == 0 {
        0
    } else {
        direct_buffer_address(env, input_buffer, "input")?
    };
    let output_address = if output_length == 0 {
        0
    } else {
        direct_buffer_address(env, output_buffer, "output")?
    };
    let input_start = input_address
        .checked_add(input_offset)
        .context("input buffer address overflow")?;
    let output_start = output_address
        .checked_add(output_offset)
        .context("output buffer address overflow")?;

    // If the two regions overlap (for example the caller passes the same ByteBuffer for
    // input and output), stage the input bytes first: Rust requires `&[u8]` and
    // `&mut [u8]` to never alias. The guest already receives a copy in linear memory, so
    // this only duplicates the host-side input for that call.
    let overlaps = input_length > 0
        && output_length > 0
        && input_start < output_start + output_length
        && output_start < input_start + input_length;

    let written = if overlaps {
        // SAFETY: Java guarantees the direct buffer memory at `input_start` is valid for
        // `input_length` bytes for the duration of this native call.
        let staged =
            unsafe { std::slice::from_raw_parts(input_start as *const u8, input_length) }.to_vec();
        // SAFETY: same guarantee for the output region; `staged` is a separate allocation,
        // so this mutable slice no longer aliases any Rust reference.
        let output =
            unsafe { std::slice::from_raw_parts_mut(output_start as *mut u8, output_length) };
        with_instance(handle, |instance| {
            instance.call_bytes_into(func_name, &staged, output)
        })?
    } else {
        // SAFETY: Java guarantees both direct buffer regions are valid for the duration of
        // this native call, and the overlap check above proved they do not alias.
        let input: &[u8] = if input_length == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(input_start as *const u8, input_length) }
        };
        // SAFETY: as above; distinct, non-overlapping region.
        let output: &mut [u8] = if output_length == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(output_start as *mut u8, output_length) }
        };
        with_instance(handle, |instance| {
            instance.call_bytes_into(func_name, input, output)
        })?
    };

    jint::try_from(written).context("module output is too large for a Java int")
}

// ---------------------------------------------------------------------------
// JNI exports
//
// Names follow the JNI mangling scheme for `dev.wasmcore.internal.NativeBindings`:
//   Java_<package>_<Class>_<method>
// None of the native methods are overloaded, so no signature mangling is needed.
// ---------------------------------------------------------------------------

/// `static native long load(byte[] wasmBytes, long fuelLimit, long timeoutMillis,
/// long memoryLimitBytes, long maxModuleBytes, String[] hostModules, String[] hostNames,
/// Object[] hostCallbacks)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_load<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    wasm_bytes: JByteArray<'local>,
    fuel_limit: jlong,
    timeout_millis: jlong,
    memory_limit_bytes: jlong,
    max_module_bytes: jlong,
    host_modules: JObjectArray<'local>,
    host_names: JObjectArray<'local>,
    host_callbacks: JObjectArray<'local>,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        // Capture the JavaVM before any host closure can run.
        let _ = java_vm(env)?;
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        let host_functions = read_host_functions(env, &host_modules, &host_names, &host_callbacks)?;
        load_impl(
            &bytes,
            fuel_limit,
            timeout_ms,
            memory_limit,
            max_module_bytes,
            &host_functions,
        )
    })
}

/// `static native boolean reload(long handle, byte[] wasmBytes, long fuelLimit,
/// long timeoutMillis, long memoryLimitBytes, long maxModuleBytes, String[] hostModules,
/// String[] hostNames, Object[] hostCallbacks)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_reload<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    wasm_bytes: JByteArray<'local>,
    fuel_limit: jlong,
    timeout_millis: jlong,
    memory_limit_bytes: jlong,
    max_module_bytes: jlong,
    host_modules: JObjectArray<'local>,
    host_names: JObjectArray<'local>,
    host_callbacks: JObjectArray<'local>,
) -> jboolean {
    jni_guard(&mut env, JNI_FALSE, |env| {
        let _ = java_vm(env)?;
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        let host_functions = read_host_functions(env, &host_modules, &host_names, &host_callbacks)?;
        Ok(
            if reload_impl(
                handle,
                &bytes,
                fuel_limit,
                timeout_ms,
                memory_limit,
                max_module_bytes,
                &host_functions,
            )? {
                JNI_TRUE
            } else {
                JNI_FALSE
            },
        )
    })
}

/// `static native long compile(byte[] wasmBytes, long maxModuleBytes)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_compile<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    wasm_bytes: JByteArray<'local>,
    max_module_bytes: jlong,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        let bytes = read_bytes(env, &wasm_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        compile_impl(&bytes, max_module_bytes)
    })
}

/// `static native long instantiateCompiled(long compiledHandle, long fuelLimit,
/// long timeoutMillis, long memoryLimitBytes, String[] hostModules, String[] hostNames,
/// Object[] hostCallbacks)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_instantiateCompiled<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    compiled_handle: jlong,
    fuel_limit: jlong,
    timeout_millis: jlong,
    memory_limit_bytes: jlong,
    host_modules: JObjectArray<'local>,
    host_names: JObjectArray<'local>,
    host_callbacks: JObjectArray<'local>,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        let _ = java_vm(env)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let host_functions = read_host_functions(env, &host_modules, &host_names, &host_callbacks)?;
        instantiate_compiled_impl(
            compiled_handle,
            fuel_limit,
            timeout_ms,
            memory_limit,
            &host_functions,
        )
    })
}

/// `static native void releaseCompiled(long compiledHandle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_releaseCompiled<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    compiled_handle: jlong,
) {
    jni_guard(&mut env, (), |_env| {
        release_compiled_impl(compiled_handle);
        Ok(())
    })
}

/// `static native void unload(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_unload<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    jni_guard(&mut env, (), |_env| {
        unload_impl(handle);
        Ok(())
    })
}

/// `static native boolean cancel(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_cancel<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jboolean {
    jni_guard(&mut env, JNI_FALSE, |_env| {
        Ok(if cancel_impl(handle) {
            JNI_TRUE
        } else {
            JNI_FALSE
        })
    })
}

/// `static native int callInt(long handle, String funcName, int a, int b)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callInt<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    a: jint,
    b: jint,
) -> jint {
    jni_guard(&mut env, 0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_int_impl(handle, &func_name, a, b)
    })
}

/// `static native int callInt0(long handle, String funcName)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callInt0<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
) -> jint {
    jni_guard(&mut env, 0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_int0_impl(handle, &func_name)
    })
}

/// `static native int callInt1(long handle, String funcName, int a)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callInt1<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    a: jint,
) -> jint {
    jni_guard(&mut env, 0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_int1_impl(handle, &func_name, a)
    })
}

/// `static native void callVoid(long handle, String funcName)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callVoid<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
) {
    jni_guard(&mut env, (), |env| {
        let func_name = read_string(env, &func_name)?;
        call_void_impl(handle, &func_name)
    })
}

/// `static native long callLong(long handle, String funcName, long a, long b)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callLong<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    a: jlong,
    b: jlong,
) -> jlong {
    jni_guard(&mut env, 0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_long_impl(handle, &func_name, a, b)
    })
}

/// `static native double callDouble(long handle, String funcName, double a, double b)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callDouble<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    a: jdouble,
    b: jdouble,
) -> jdouble {
    jni_guard(&mut env, 0.0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_double_impl(handle, &func_name, a, b)
    })
}

/// `static native boolean hasExport(long handle, String name)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_hasExport<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    name: JString<'local>,
) -> jboolean {
    jni_guard(&mut env, JNI_FALSE, |env| {
        let name = read_string(env, &name)?;
        Ok(if has_export_impl(handle, &name)? {
            JNI_TRUE
        } else {
            JNI_FALSE
        })
    })
}

/// `static native byte[] readMemory(long handle, int offset, int length)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_readMemory<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jint,
    length: jint,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let bytes = read_memory_impl(handle, offset, length)?;
        let array = env
            .byte_array_from_slice(&bytes)
            .context("failed to copy memory bytes into the JVM")?;
        Ok(array.into_raw())
    })
}

/// `static native void writeMemory(long handle, int offset, byte[] data)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_writeMemory<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jint,
    data: JByteArray<'local>,
) {
    jni_guard(&mut env, (), |env| {
        let bytes = read_bytes(env, &data)?;
        write_memory_impl(handle, offset, &bytes)
    })
}

/// `static native long memorySize(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_memorySize<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlong {
    jni_guard(&mut env, 0, |_env| {
        let size = memory_size_impl(handle)?;
        jlong::try_from(size).context("linear memory is too large for a Java long")
    })
}

/// `static native int allocate(long handle, int size)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_allocate<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    size: jint,
) -> jint {
    jni_guard(&mut env, 0, |_env| allocate_impl(handle, size))
}

/// `static native byte[] callBytes(long handle, String funcName, byte[] input)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callBytes<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    input: JByteArray<'local>,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let func_name = read_string(env, &func_name)?;
        let input = read_bytes(env, &input)?;
        let output = call_bytes_impl(handle, &func_name, &input)?;
        let array = env
            .byte_array_from_slice(&output)
            .context("failed to copy result byte array into the JVM")?;
        // `into_raw` releases the local reference wrapper without deleting the local
        // reference; ownership of that reference passes to the JVM as the return value.
        Ok(array.into_raw())
    })
}

/// `static native int callBytesDirect(long handle, String funcName, ByteBuffer input,
/// int inputOffset, int inputLength, ByteBuffer output, int outputOffset, int outputLength)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callBytesDirect<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    input_buffer: JByteBuffer<'local>,
    input_offset: jint,
    input_length: jint,
    output_buffer: JByteBuffer<'local>,
    output_offset: jint,
    output_length: jint,
) -> jint {
    jni_guard(&mut env, 0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_bytes_direct_impl(
            env,
            handle,
            &func_name,
            &input_buffer,
            input_offset,
            input_length,
            &output_buffer,
            output_offset,
            output_length,
        )
    })
}

// ---------------------------------------------------------------------------
// Unit tests (no JVM required: Wasmtime compiles WAT text directly).
// Java host callbacks are exercised end to end by the JUnit integration tests;
// the linker wiring and host-failure classification are tested here with Rust closures.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Mirrors `WasmModuleOptions.DEFAULT_MAX_MODULE_BYTES` (64 MiB).
    const DEFAULT_MAX_MODULE_BYTES: usize = 64 * 1024 * 1024;

    const ADD_WAT: &str = r#"(module
        (func (export "add") (param i32 i32) (result i32)
            local.get 0
            local.get 1
            i32.add))"#;

    const ADD_PLUS_100_WAT: &str = r#"(module
        (func (export "add") (param i32 i32) (result i32)
            local.get 0
            local.get 1
            i32.add
            i32.const 100
            i32.add))"#;

    const TRAP_WAT: &str = r#"(module
        (func (export "add") (param i32 i32) (result i32)
            local.get 0
            local.get 1
            i32.add)
        (func (export "div") (param i32 i32) (result i32)
            local.get 0
            local.get 1
            i32.div_s)
        (func (export "boom") (param i32 i32) (result i32)
            unreachable)
        (func (export "spin") (param i32 i32) (result i32)
            (loop $l
                br $l)
            i32.const 0))"#;

    const TYPED_WAT: &str = r#"(module
        (func (export "mul64") (param i64 i64) (result i64)
            local.get 0
            local.get 1
            i64.mul)
        (func (export "mid") (param f64 f64) (result f64)
            local.get 0
            local.get 1
            f64.add
            f64.const 0.5
            f64.mul)
        (func (export "spin") (param i32 i32) (result i32)
            (loop $l
                br $l)
            i32.const 0))"#;

    const ECHO_WAT: &str = r#"(module
        (memory (export "memory") 1)
        (func (export "wasmcore_alloc") (param i32) (result i32)
            i32.const 1024)
        (func (export "echo") (param $ptr i32) (param $len i32) (result i64)
            (i64.or
                (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
                (i64.extend_i32_u (local.get $len)))))"#;

    const IMPORT_WAT: &str = r#"(module
        (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
        (func (export "call_host") (param i32 i32) (result i32)
            local.get 0
            local.get 1
            call $host_add))"#;

    const MEMORY_WAT: &str = r#"(module
        (memory (export "memory") 1)
        (func (export "grow") (param i32 i32) (result i32)
            local.get 0
            memory.grow)
        (func (export "pages") (param i32 i32) (result i32)
            memory.size))"#;

    const VARIADIC_WAT: &str = r#"(module
        (memory (export "memory") 1)
        (global $counter (mut i32) (i32.const 0))
        (func (export "bump") (result i32)
            (global.set $counter (i32.add (global.get $counter) (i32.const 1)))
            (global.get $counter))
        (func (export "inc") (param i32) (result i32)
            (i32.add (local.get 0) (i32.const 1)))
        (func (export "reset")
            (global.set $counter (i32.const 0)))
        (func (export "wasmcore_alloc") (param i32) (result i32)
            (i32.const 512)))"#;

    fn load(bytes: &[u8]) -> i64 {
        load_impl(
            bytes,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
        )
        .expect("module should load")
    }

    #[test]
    fn load_call_and_unload() {
        let handle = load(ADD_WAT.as_bytes());
        assert!(handle > 0);
        assert_eq!(call_int_impl(handle, "add", 10, 32).unwrap(), 42);

        unload_impl(handle);
        let error = call_int_impl(handle, "add", 1, 2).unwrap_err().to_string();
        assert!(error.contains("unknown or already unloaded"), "{error}");

        // Unloading twice is a harmless no-op; cancelling an unknown handle is reported.
        unload_impl(handle);
        assert!(!cancel_impl(handle));
    }

    #[test]
    fn handles_are_unique_and_independent() {
        let first = load(ADD_WAT.as_bytes());
        let second = load(ADD_PLUS_100_WAT.as_bytes());
        assert_ne!(first, second);
        assert_eq!(call_int_impl(first, "add", 1, 2).unwrap(), 3);
        assert_eq!(call_int_impl(second, "add", 1, 2).unwrap(), 103);
        unload_impl(first);
        unload_impl(second);
    }

    #[test]
    fn missing_exports_and_bad_signatures_are_reported() {
        let handle = load(ADD_WAT.as_bytes());
        let error = call_int_impl(handle, "nope", 0, 0).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("nope"), "{message}");
        assert!(message.contains("(i32, i32) -> i32"), "{message}");
        // Not a structured trap or load failure: a plain WasmExecutionException.
        assert!(error.downcast_ref::<GuestTrap>().is_none());
        assert!(error.downcast_ref::<LoadFailure>().is_none());
        unload_impl(handle);
    }

    #[test]
    fn reload_swaps_the_instance_in_place() {
        let handle = load(ADD_WAT.as_bytes());
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 3);

        assert!(reload_impl(
            handle,
            ADD_PLUS_100_WAT.as_bytes(),
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[]
        )
        .unwrap());
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 103);

        // A failed reload must leave the running instance untouched and be classified as
        // a load failure.
        let error = reload_impl(
            handle,
            b"this is not wasm",
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
        )
        .unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some());
        assert!(format!("{error:#}").contains("compile WebAssembly module"));
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 103);

        // Reloading an unknown handle reports "not swapped" rather than failing.
        unload_impl(handle);
        assert!(!reload_impl(
            handle,
            ADD_WAT.as_bytes(),
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[]
        )
        .unwrap());
    }

    #[test]
    fn traps_are_classified_and_the_instance_stays_usable() {
        let handle = load(TRAP_WAT.as_bytes());

        let divide = call_int_impl(handle, "div", 1, 0).unwrap_err();
        let divide_trap = divide.downcast_ref::<GuestTrap>().expect("divide is a trap");
        assert_eq!(divide_trap.kind, "INTEGER_DIVIDE_BY_ZERO");
        assert_eq!(divide_trap.function, "div");
        assert!(divide_trap.to_string().contains("divide by zero"), "{divide_trap}");

        let boom = call_int_impl(handle, "boom", 0, 0).unwrap_err();
        let boom_trap = boom.downcast_ref::<GuestTrap>().expect("boom is a trap");
        assert_eq!(boom_trap.kind, "UNREACHABLE");
        assert!(boom_trap.to_string().contains("unreachable"), "{boom_trap}");

        // Traps do not poison the store: the next call works normally.
        assert_eq!(call_int_impl(handle, "add", 10, 32).unwrap(), 42);
        unload_impl(handle);
    }

    #[test]
    fn fuel_limit_terminates_infinite_loops_and_is_refilled_per_call() {
        let handle = load(TRAP_WAT.as_bytes());

        let error = call_int_impl(handle, "spin", 0, 0).unwrap_err();
        let fuel = error
            .downcast_ref::<FuelExhausted>()
            .expect("spin should exhaust fuel");
        assert_eq!(fuel.limit, DEFAULT_FUEL_PER_CALL);
        assert_eq!(fuel.function, "spin");
        assert!(error.to_string().contains("fuel exhausted"), "{error}");

        // The store keeps working after fuel exhaustion because every call starts
        // from a full budget again.
        assert_eq!(call_int_impl(handle, "add", 10, 32).unwrap(), 42);
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 3);
        unload_impl(handle);
    }

    #[test]
    fn custom_fuel_limit_is_applied_and_reported() {
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[])
            .unwrap();
        let error = call_int_impl(handle, "spin", 0, 0).unwrap_err();
        let fuel = error.downcast_ref::<FuelExhausted>().unwrap();
        assert_eq!(fuel.limit, 1_000);
        assert!(error.to_string().contains("limit of 1000 units"), "{error}");

        // Other calls still start from the same (small) budget and succeed.
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        unload_impl(handle);

        // A zero budget is rejected before instantiation.
        let error = load_impl(TYPED_WAT.as_bytes(), 0, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[]).unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some(), "{error:#}");
        assert!(format!("{error:#}").contains("fuelLimit"), "{error:#}");
    }

    #[test]
    fn wall_clock_timeout_interrupts_runaway_guests() {
        // Huge fuel budget so that only the wall-clock timeout can stop the loop.
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000_000_000_000, 120, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[])
            .unwrap();
        let started = Instant::now();
        let error = call_int_impl(handle, "spin", 0, 0).unwrap_err();
        let elapsed = started.elapsed();

        let timeout = error.downcast_ref::<CallTimeout>().expect("expected a timeout");
        assert_eq!(timeout.function, "spin");
        assert_eq!(timeout.timeout_ms, 120);
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(error.to_string().contains("120 ms"), "{error}");
        assert!(elapsed >= Duration::from_millis(80), "fired too early: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(10), "fired too late: {elapsed:?}");

        // The deadline is reset for every call and the instance stays usable.
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        unload_impl(handle);
    }

    #[test]
    fn cancel_interrupts_a_call_from_another_thread() {
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000_000_000_000, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[])
            .unwrap();
        let worker = std::thread::spawn(move || call_int_impl(handle, "spin", 0, 0));

        std::thread::sleep(Duration::from_millis(80));
        assert!(cancel_impl(handle), "handle should still be loaded");
        let started = Instant::now();
        let error = worker.join().expect("worker thread must not panic").unwrap_err();
        let elapsed = started.elapsed();

        let cancelled = error.downcast_ref::<CallCancelled>().expect("expected cancellation");
        assert_eq!(cancelled.function, "spin");
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(elapsed < Duration::from_secs(5), "cancel took too long: {elapsed:?}");

        // The flag is reset for the next call, so the module is immediately usable.
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        unload_impl(handle);
    }

    #[test]
    fn memory_limit_is_enforced_on_growth_and_instantiation() {
        // One page (64 KiB) allowed: growing by one page must fail, memory stays at 1 page.
        let handle = load_impl(MEMORY_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, 64 * 1024, DEFAULT_MAX_MODULE_BYTES, &[])
            .unwrap();
        assert_eq!(call_int_impl(handle, "pages", 0, 0).unwrap(), 1);
        let error = call_int_impl(handle, "grow", 1, 0).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("memory"), "{message}");
        let limit = error
            .downcast_ref::<GuestMemoryLimit>()
            .expect("a denied memory.grow must be classified as a guest memory limit failure");
        assert_eq!(limit.function, "grow");
        assert_eq!(call_int_impl(handle, "pages", 0, 0).unwrap(), 1, "memory must not have grown");
        // Growing by zero pages is still allowed.
        assert_eq!(call_int_impl(handle, "grow", 0, 0).unwrap(), 1);
        assert_eq!(call_int_impl(handle, "pages", 0, 0).unwrap(), 1);
        unload_impl(handle);

        // The default (256 MiB) budget allows growth.
        let handle = load(MEMORY_WAT.as_bytes());
        assert_eq!(call_int_impl(handle, "grow", 1, 0).unwrap(), 1);
        assert_eq!(call_int_impl(handle, "pages", 0, 0).unwrap(), 2);
        unload_impl(handle);

        // A module whose *initial* memory exceeds the limit fails to instantiate.
        let two_pages = r#"(module (memory (export "memory") 2))"#;
        let error = load_impl(two_pages.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, 64 * 1024, DEFAULT_MAX_MODULE_BYTES, &[]).unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some(), "{error:#}");
        assert!(format!("{error:#}").contains("instantiate WebAssembly module"), "{error:#}");
    }

    #[test]
    fn typed_calls_handle_i64_and_f64() {
        let handle = load(TYPED_WAT.as_bytes());
        assert_eq!(
            call_long_impl(handle, "mul64", 1_000_000_000, -3).unwrap(),
            -3_000_000_000
        );
        assert_eq!(call_double_impl(handle, "mid", 2.0, 5.0).unwrap(), 3.5);

        let wrong = format!("{:#}", call_long_impl(handle, "mid", 1, 2).unwrap_err());
        assert!(wrong.contains("mid"), "{wrong}");
        assert!(wrong.contains("(i64, i64) -> i64"), "{wrong}");

        let wrong = format!("{:#}", call_double_impl(handle, "mul64", 1.0, 2.0).unwrap_err());
        assert!(wrong.contains("(f64, f64) -> f64"), "{wrong}");
        unload_impl(handle);
    }

    #[test]
    fn has_export_reports_module_exports() {
        let handle = load(ADD_WAT.as_bytes());
        assert!(has_export_impl(handle, "add").unwrap());
        assert!(!has_export_impl(handle, "missing").unwrap());

        let echo = load(ECHO_WAT.as_bytes());
        assert!(has_export_impl(echo, "memory").unwrap());
        assert!(has_export_impl(echo, "echo").unwrap());
        unload_impl(handle);
        unload_impl(echo);
    }

    #[test]
    fn invalid_wasm_is_rejected_as_a_load_failure() {
        let error = load_impl(b"\0asm not really", DEFAULT_FUEL_PER_CALL, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[])
            .unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some());
        assert!(format!("{error:#}").contains("compile WebAssembly module"), "{error:#}");
    }

    #[test]
    fn call_bytes_writes_input_and_reads_the_packed_output() {
        let handle = load(ECHO_WAT.as_bytes());

        assert_eq!(
            call_bytes_impl(handle, "echo", b"hello wasm").unwrap(),
            b"hello wasm"
        );
        // Empty input skips the allocator entirely and a zero-length result is valid.
        assert_eq!(call_bytes_impl(handle, "echo", b"").unwrap(), b"");

        unload_impl(handle);
    }

    #[test]
    fn call_bytes_into_writes_to_the_provided_output_buffer() {
        let handle = load(ECHO_WAT.as_bytes());

        let mut output = [0u8; 16];
        let written = with_instance(handle, |instance| {
            instance.call_bytes_into("echo", b"hello", &mut output)
        })
        .unwrap();
        assert_eq!(written, 5);
        assert_eq!(&output[..written], b"hello");

        let mut too_small = [0u8; 2];
        let error = with_instance(handle, |instance| {
            instance.call_bytes_into("echo", b"hello", &mut too_small)
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("too small"), "{error}");
        assert!(error.contains('5'), "{error}");

        let written = with_instance(handle, |instance| {
            instance.call_bytes_into("echo", b"", &mut output)
        })
        .unwrap();
        assert_eq!(written, 0);

        unload_impl(handle);
    }

    #[test]
    fn call_bytes_rejects_modules_without_the_required_exports() {
        let handle = load(ADD_WAT.as_bytes());

        let error = format!("{:#}", call_bytes_impl(handle, "echo", b"data").unwrap_err());
        assert!(error.contains("memory"), "{error}");

        let no_alloc = r#"(module
            (memory (export "memory") 1)
            (func (export "echo") (param i32 i32) (result i64) i64.const 0))"#;
        let second = load(no_alloc.as_bytes());
        let error = format!("{:#}", call_bytes_impl(second, "echo", b"data").unwrap_err());
        assert!(error.contains("wasmcore_alloc"), "{error}");

        unload_impl(handle);
        unload_impl(second);
    }

    #[test]
    fn modules_with_imports_need_host_functions() {
        let error = load_impl(IMPORT_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[])
            .unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.contains("instantiate WebAssembly module"), "{message}");
        assert!(message.contains("host_add"), "{message}");
    }

    #[test]
    fn host_failure_markers_survive_wasmtime_error_wrapping() {
        let engine = engine().unwrap();
        let mut linker: Linker<StoreData> = Linker::new(engine);
        linker
            .func_wrap(
                "env",
                "host_add",
                |_caller: Caller<'_, StoreData>, a: i32, b: i32| -> wasmtime::Result<i32> {
                    if a < 0 {
                        Err(wasmtime::Error::new(HostFailure {
                            host_function: "env.host_add".to_owned(),
                            message: "host function `env.host_add` threw java.lang.IllegalStateException: boom".to_owned(),
                        }))
                    } else {
                        Ok(a + b)
                    }
                },
            )
            .unwrap();

        let module = Module::new(engine, IMPORT_WAT.as_bytes()).unwrap();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut store = Store::new(engine, build_store_data(DEFAULT_MEMORY_LIMIT_BYTES, cancel_flag));
        store.limiter(|data| &mut data.limits);
        store.set_fuel(DEFAULT_FUEL_PER_CALL).unwrap();
        // This hand-built store has no epoch-deadline callback; keep it far away.
        store.set_epoch_deadline(u64::MAX);
        let instance = linker.instantiate(&mut store, &module).unwrap();
        let call_host = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "call_host")
            .unwrap();

        // The registered host function is invoked with the guest's arguments.
        assert_eq!(call_host.call(&mut store, (20, 22)).unwrap(), 42);

        // A failing host closure carries its marker through Wasmtime's error type.
        let error = anyhow::Error::from(call_host.call(&mut store, (-1, 2)).unwrap_err());
        let host = error
            .downcast_ref::<HostFailure>()
            .expect("HostFailure must survive wasmtime error wrapping");
        assert_eq!(host.host_function, "env.host_add");
        assert!(host.message.contains("IllegalStateException: boom"), "{}", host.message);
    }

    #[test]
    fn unpack_buffer_decodes_high_and_low_words() {
        let packed = ((1024u64 << 32) | 7u64) as i64;
        assert_eq!(unpack_buffer(packed), (1024, 7));
        assert_eq!(unpack_buffer(0), (0, 0));
        assert_eq!(unpack_buffer(-1), (u32::MAX as usize, u32::MAX as usize));
    }

    #[test]
    fn panics_are_converted_to_strings() {
        let payload = catch_unwind(|| panic!("kaboom")).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "kaboom");

        let owned: Box<dyn Any + Send> = Box::new(String::from("owned panic"));
        assert_eq!(panic_message(owned.as_ref()), "owned panic");

        let other: Box<dyn Any + Send> = Box::new(42u32);
        assert_eq!(panic_message(other.as_ref()), "unknown panic payload");
    }

    #[test]
    fn call_variants_and_memory_helpers_work() {
        let handle = load(VARIADIC_WAT.as_bytes());

        // () -> i32
        assert_eq!(call_int0_impl(handle, "bump").unwrap(), 1);
        assert_eq!(call_int0_impl(handle, "bump").unwrap(), 2);
        // () -> ()
        call_void_impl(handle, "reset").unwrap();
        assert_eq!(call_int0_impl(handle, "bump").unwrap(), 1);
        // (i32) -> i32
        assert_eq!(call_int1_impl(handle, "inc", 41).unwrap(), 42);

        // Wrong shapes are reported with the expected signature.
        let error = format!("{:#}", call_int1_impl(handle, "reset", 1).unwrap_err());
        assert!(error.contains("(i32) -> i32"), "{error}");
        let error = format!("{:#}", call_void_impl(handle, "bump").unwrap_err());
        assert!(error.contains("() -> ()"), "{error}");
        let error = format!("{:#}", call_int0_impl(handle, "inc").unwrap_err());
        assert!(error.contains("() -> i32"), "{error}");

        // Memory helpers.
        assert_eq!(memory_size_impl(handle).unwrap(), 65_536);
        write_memory_impl(handle, 100, b"hello").unwrap();
        assert_eq!(read_memory_impl(handle, 100, 5).unwrap(), b"hello");
        assert_eq!(read_memory_impl(handle, 100, 0).unwrap(), b"");

        let error = format!("{:#}", read_memory_impl(handle, 65_534, 4).unwrap_err());
        assert!(error.contains("out of bounds"), "{error}");
        let error = format!("{:#}", write_memory_impl(handle, 65_535, b"ab").unwrap_err());
        assert!(error.contains("out of bounds"), "{error}");
        assert!(read_memory_impl(handle, 0, -1).is_err());
        // Offsets are unsigned wasm addresses, so negative ints are high addresses.
        let error = format!("{:#}", read_memory_impl(handle, -1, 1).unwrap_err());
        assert!(error.contains("out of bounds"), "{error}");

        // Guest allocator.
        assert_eq!(allocate_impl(handle, 64).unwrap(), 512);
        assert!(allocate_impl(handle, -1).is_err());

        unload_impl(handle);
        let error = format!("{:#}", read_memory_impl(handle, 0, 1).unwrap_err());
        assert!(error.contains("unknown"), "{error}");
    }

    #[test]
    fn compiled_modules_can_be_instantiated_many_times() {
        let compiled = compile_impl(ADD_WAT.as_bytes(), DEFAULT_MAX_MODULE_BYTES).unwrap();
        assert!(compiled > 0);

        let first = instantiate_compiled_impl(
            compiled,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            &[],
        )
        .unwrap();
        let second = instantiate_compiled_impl(
            compiled,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            &[],
        )
        .unwrap();
        assert_ne!(first, second);
        assert_ne!(first, compiled);
        assert_eq!(call_int_impl(first, "add", 10, 32).unwrap(), 42);
        assert_eq!(call_int_impl(second, "add", 1, 2).unwrap(), 3);

        // Releasing the compiled module does not affect existing instances...
        release_compiled_impl(compiled);
        assert_eq!(call_int_impl(first, "add", 20, 22).unwrap(), 42);
        // ...but new instances can no longer be created from it.
        let error = instantiate_compiled_impl(
            compiled,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            &[],
        )
        .unwrap_err();
        assert!(format!("{:#}", error).contains("compiled module handle"), "{error:#}");
        // Releasing twice is harmless.
        release_compiled_impl(compiled);

        unload_impl(first);
        unload_impl(second);

        // Invalid wasm is rejected at compile time as a load failure; valid handles release cleanly.
        let error = compile_impl(b"not wasm", DEFAULT_MAX_MODULE_BYTES).unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some());
        let valid = compile_impl(ADD_WAT.as_bytes(), DEFAULT_MAX_MODULE_BYTES).unwrap();
        release_compiled_impl(valid);
    }

    #[test]
    fn max_module_bytes_is_enforced_at_compile_time() {
        let error = compile_impl(ADD_WAT.as_bytes(), 8).unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some());
        assert!(format!("{:#}", error).contains("too large"), "{error:#}");

        let error = load_impl(
            ADD_WAT.as_bytes(),
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            8,
            &[],
        )
        .unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some());
        assert!(format!("{:#}", error).contains("too large"), "{error:#}");

        let compiled = compile_impl(ADD_WAT.as_bytes(), 1024).unwrap();
        release_compiled_impl(compiled);
        let loaded = load_impl(
            ADD_WAT.as_bytes(),
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            1024,
            &[],
        )
        .unwrap();
        assert_eq!(call_int_impl(loaded, "add", 1, 2).unwrap(), 3);
        unload_impl(loaded);
    }

    #[test]
    fn argument_parsing_and_trap_kinds() {
        assert_eq!(buffer_region("input", 4, 8).unwrap(), (4, 8));
        assert_eq!(buffer_region("input", 0, 0).unwrap(), (0, 0));
        assert!(buffer_region("input", -1, 8).is_err());
        assert!(buffer_region("output", 0, -1).is_err());

        assert_eq!(parse_fuel_limit(1).unwrap(), 1);
        assert!(parse_fuel_limit(0).is_err());
        assert!(parse_fuel_limit(-5).is_err());

        assert_eq!(parse_timeout_millis(0).unwrap(), 0);
        assert_eq!(parse_timeout_millis(250).unwrap(), 250);
        assert!(parse_timeout_millis(-1).is_err());

        assert_eq!(parse_memory_limit(64 * 1024).unwrap(), 64 * 1024);
        assert!(parse_memory_limit(0).is_err());
        assert!(parse_memory_limit(-1).is_err());
        assert!(parse_memory_limit(MAX_MEMORY_LIMIT_BYTES as i64 + 1).is_err());

        assert_eq!(parse_max_module_bytes(1).unwrap(), 1);
        assert_eq!(parse_max_module_bytes(1024).unwrap(), 1024);
        assert!(parse_max_module_bytes(0).is_err());
        assert!(parse_max_module_bytes(-1).is_err());

        assert_eq!(trap_kind(Trap::UnreachableCodeReached), "UNREACHABLE");
        assert_eq!(trap_kind(Trap::IntegerDivisionByZero), "INTEGER_DIVIDE_BY_ZERO");
        assert_eq!(trap_kind(Trap::MemoryOutOfBounds), "OUT_OF_BOUNDS_MEMORY");
        assert_eq!(trap_kind(Trap::OutOfFuel), "FUEL_EXHAUSTED");
        assert_eq!(trap_kind(Trap::StackOverflow), "STACK_EXHAUSTED");
        assert!(looks_like_resource_limit("memory minimum size of 10 pages exceeds memory limits"));
        assert!(looks_like_resource_limit(
            "error while executing at wasm backtrace: forcing trap when growing memory to 131072 bytes"
        ));
        assert!(!looks_like_resource_limit("integer divide by zero"));
    }
}
