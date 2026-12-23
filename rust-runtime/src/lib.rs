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
//!   declared `(module, name)` in several shapes: `(i32, i32) -> i32`, `(i64, i64) -> i64`,
//!   `(f64, f64) -> f64`, `(i32, i32) -> ()`, and a memory-aware `(i32, i32) -> i32` variant
//!   whose callback receives a `WasmHostContext` backed by a thread-local view of the
//!   calling guest's linear memory for the duration of the call. Each closure holds a JNI
//!   global reference to the Java callback; guest invocations attach the current thread to
//!   the JVM and turn Java exceptions into wasm traps.
//! * **WASI**: an optional, minimal WASI Preview 1 subset implemented in [`wasi`] (args,
//!   environment, captured/limited stdout & stderr, clocks, random, `proc_exit`; no
//!   filesystem). It is opt-in per module and deliberately independent of the
//!   `wasmtime-wasi` crate, which would force Wasmtime's `component-model` + `async`
//!   features and several extra megabytes into every bundled native library.
//! * **Typed failures**: every failure is classified into a structured error that the JNI
//!   boundary turns into a specific Java exception (`WasmLoadException`,
//!   `WasmTrapException` + `TrapKind`, `WasmFuelExhaustedException`, `WasmTimeoutException`,
//!   `WasmCancelledException`, `WasmHostException`, `WasmExitException`) while keeping
//!   readable messages.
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
//! * **Additional WASI calls** – extend [`wasi`] with more `wasi_snapshot_preview1`
//!   functions (for example read-only preopened directories) and register them in
//!   [`register_wasi_preview1`].
//! * **More host signatures** – add a [`HostFunctionKind`] variant, a linker arm in
//!   [`build_linker`], and a matching Java functional interface.
//!
//! [Wasmtime]: https://wasmtime.dev

use std::any::Any;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use jni::objects::{
    GlobalRef, JByteArray, JByteBuffer, JClass, JIntArray, JObject, JObjectArray, JString, JThrowable,
    JValue,
};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jdouble, jint, jlong, jobjectArray, jsize};
use jni::{JNIEnv, JavaVM};
use wasmtime::{
    Caller, Config, Engine, ExternType, FuncType, Instance, Linker, Memory, Module, Store,
    StoreLimits, StoreLimitsBuilder, Trap, UpdateDeadline, Val, ValType,
};

mod wasi;

use crate::wasi::{ProcExit, WasiConfig, WasiState, register_wasi_preview1};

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
const EXIT_EXCEPTION_CLASS: &str = "dev/wasmcore/WasmExitException";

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
    /// Optional minimal WASI Preview 1 state (enabled only when opted in from Java).
    wasi: Option<WasiState>,
}

/// Builds the store host state: resource limiter + interruption flags + optional WASI.
fn build_store_data(
    memory_limit_bytes: usize,
    cancel_flag: Arc<AtomicBool>,
    wasi_config: Option<&WasiConfig>,
) -> StoreData {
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
        wasi: wasi_config.map(WasiState::new),
    }
}

/// The supported Java host-callback shapes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostFunctionKind {
    /// `(i32, i32) -> i32` — `WasmHostFunction`.
    Int2Int,
    /// `(i64, i64) -> i64` — `WasmHostFunctionLong`.
    Long2Long,
    /// `(f64, f64) -> f64` — `WasmHostFunctionDouble`.
    Double2Double,
    /// `(i32, i32) -> ()` — `WasmHostFunctionVoid`.
    Int2Void,
    /// `(WasmHostContext, i32, i32) -> i32` — `WasmHostFunctionWithMemory`.
    Int2IntWithMemory,
}

impl HostFunctionKind {
    /// Decodes the wire code sent by `dev.wasmcore.internal.HostBindings`.
    fn from_wire(value: jint) -> Result<Self> {
        match value {
            0 => Ok(Self::Int2Int),
            1 => Ok(Self::Long2Long),
            2 => Ok(Self::Double2Double),
            3 => Ok(Self::Int2Void),
            4 => Ok(Self::Int2IntWithMemory),
            other => bail!("unknown host function kind: {other}"),
        }
    }
}

/// A Java host callback exposed to a guest module under `module.name`.
struct HostFunctionSpec {
    module: String,
    name: String,
    kind: HostFunctionKind,
    callback: GlobalRef,
    /// For [`HostFunctionKind::Int2IntWithMemory`]: the `WasmHostContext` object passed
    /// to the Java callback as its first argument.
    context: Option<GlobalRef>,
}

// ---------------------------------------------------------------------------
// Host-call memory view (thread-local, valid only while a memory-aware host
// function is calling into Java)
// ---------------------------------------------------------------------------

/// Raw view of the calling guest's linear memory, installed on the current thread for
/// the duration of a memory-aware host callback. Guest execution is suspended while Java
/// code runs, so the memory cannot move or grow during that window.
#[derive(Clone, Copy)]
struct HostMemoryView {
    ptr: *mut u8,
    len: usize,
}

thread_local! {
    static HOST_MEMORY: Cell<Option<HostMemoryView>> = const { Cell::new(None) };
}

/// Restores the previous host-memory view when a memory-aware host callback returns
/// (also on errors or panics), so nested host calls on other modules work correctly.
struct HostMemoryGuard {
    previous: Option<HostMemoryView>,
}

impl HostMemoryGuard {
    fn enter(ptr: *mut u8, len: usize) -> Self {
        let previous = HOST_MEMORY.with(|cell| cell.replace(Some(HostMemoryView { ptr, len })));
        HostMemoryGuard { previous }
    }
}

impl Drop for HostMemoryGuard {
    fn drop(&mut self) {
        HOST_MEMORY.with(|cell| cell.set(self.previous));
    }
}

/// Runs `body` with the host-memory view installed on the current thread.
fn with_host_memory_view<T>(body: impl FnOnce(&mut [u8]) -> Result<T>) -> Result<T> {
    HOST_MEMORY.with(|cell| {
        let view = cell.get().ok_or_else(|| {
            anyhow!(
                "host memory is only accessible while a memory-aware host function is running on this thread"
            )
        })?;
        // SAFETY: the view is installed by the memory-aware host-function closure for the
        // duration of the Java callback on this thread; guest execution is suspended, so
        // the linear memory cannot move or grow.
        let memory = unsafe { std::slice::from_raw_parts_mut(view.ptr, view.len) };
        body(memory)
    })
}

fn host_read_memory_impl(offset: i32, length: i32) -> Result<Vec<u8>> {
    let length = usize::try_from(length)
        .map_err(|_| anyhow!("read length must not be negative, got {length}"))?;
    let start = offset as u32 as usize;
    with_host_memory_view(|memory| {
        let end = start
            .checked_add(length)
            .context("memory read range overflow")?;
        let slice = memory.get(start..end).ok_or_else(|| {
            anyhow!(
                "memory range {start}..{end} is out of bounds (linear memory is {} bytes)",
                memory.len()
            )
        })?;
        Ok(slice.to_vec())
    })
}

fn host_write_memory_impl(offset: i32, data: &[u8]) -> Result<()> {
    let start = offset as u32 as usize;
    with_host_memory_view(|memory| {
        let end = start
            .checked_add(data.len())
            .context("memory write range overflow")?;
        let memory_len = memory.len();
        let destination = memory.get_mut(start..end).ok_or_else(|| {
            anyhow!(
                "memory range {start}..{end} is out of bounds (linear memory is {memory_len} bytes)"
            )
        })?;
        destination.copy_from_slice(data);
        Ok(())
    })
}

fn host_memory_size_impl() -> Result<u64> {
    with_host_memory_view(|memory| Ok(memory.len() as u64))
}

// ---------------------------------------------------------------------------
// Export / import metadata
// ---------------------------------------------------------------------------

/// Description of one export or import of a module (for `exports()` / `imports()`).
#[derive(Clone, Debug)]
struct ExternInfo {
    /// Import module name; empty for exports.
    module: String,
    name: String,
    /// `function`, `memory`, `table`, `global` or `other`.
    kind: &'static str,
    /// Function signatures look like `(i32, i32) -> i32`; other kinds get a short type
    /// description such as `min=1 pages, max=unbounded`.
    signature: String,
}

fn describe_func_type(ty: &FuncType) -> String {
    let params: Vec<String> = ty.params().map(|param| param.to_string()).collect();
    let results: Vec<String> = ty.results().map(|result| result.to_string()).collect();
    let results = match results.len() {
        0 => "()".to_owned(),
        1 => results[0].clone(),
        _ => format!("({})", results.join(", ")),
    };
    format!("({}) -> {results}", params.join(", "))
}

fn describe_extern_type(ty: &ExternType) -> (&'static str, String) {
    match ty {
        ExternType::Func(func) => ("function", describe_func_type(func)),
        ExternType::Memory(memory) => (
            "memory",
            format!(
                "min={} pages, max={}",
                memory.minimum(),
                memory
                    .maximum()
                    .map_or_else(|| "unbounded".to_owned(), |max| format!("{max} pages"))
            ),
        ),
        ExternType::Table(table) => (
            "table",
            format!(
                "{} min={}, max={}",
                table.element(),
                table.minimum(),
                table
                    .maximum()
                    .map_or_else(|| "unbounded".to_owned(), |max| max.to_string())
            ),
        ),
        ExternType::Global(global) => (
            "global",
            format!(
                "{} {}",
                global.content(),
                match global.mutability() {
                    wasmtime::Mutability::Const => "const",
                    wasmtime::Mutability::Var => "mutable",
                }
            ),
        ),
        _ => ("other", "unknown".to_owned()),
    }
}

/// Collects the export and import descriptions of a compiled module.
fn describe_module(module: &Module) -> (Vec<ExternInfo>, Vec<ExternInfo>) {
    let mut exports: Vec<ExternInfo> = module
        .exports()
        .map(|export| {
            let (kind, signature) = describe_extern_type(&export.ty());
            ExternInfo {
                module: String::new(),
                name: export.name().to_owned(),
                kind,
                signature,
            }
        })
        .collect();
    exports.sort_by(|a, b| a.name.cmp(&b.name));

    let mut imports: Vec<ExternInfo> = module
        .imports()
        .map(|import| {
            let (kind, signature) = describe_extern_type(&import.ty());
            ExternInfo {
                module: import.module().to_owned(),
                name: import.name().to_owned(),
                kind,
                signature,
            }
        })
        .collect();
    imports.sort_by(|a, b| {
        (a.module.as_str(), a.name.as_str()).cmp(&(b.module.as_str(), b.name.as_str()))
    });
    (exports, imports)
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
    /// Sorted export descriptions of the module (`hasExport`, `exports()`).
    exports: Vec<ExternInfo>,
    /// Sorted import descriptions of the module (`imports()`).
    imports: Vec<ExternInfo>,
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

    /// Calls an exported function with signature `() -> i64`.
    fn call_long0(&mut self, func_name: &str) -> Result<i64> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(), i64>(&mut self.store, func_name),
        )
        .with_context(|| format!("failed to resolve export `{func_name}` with signature () -> i64"))?;
        match from_wasmtime(func.call(&mut self.store, ())) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `(i64) -> i64`.
    fn call_long1(&mut self, func_name: &str, a: i64) -> Result<i64> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<i64, i64>(&mut self.store, func_name),
        )
        .with_context(|| format!("failed to resolve export `{func_name}` with signature (i64) -> i64"))?;
        match from_wasmtime(func.call(&mut self.store, a)) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `() -> f64`.
    fn call_double0(&mut self, func_name: &str) -> Result<f64> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(), f64>(&mut self.store, func_name),
        )
        .with_context(|| format!("failed to resolve export `{func_name}` with signature () -> f64"))?;
        match from_wasmtime(func.call(&mut self.store, ())) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.classify_call_error(func_name, error)),
        }
    }

    /// Calls an exported function with signature `(f64) -> f64`.
    fn call_double1(&mut self, func_name: &str, a: f64) -> Result<f64> {
        self.prepare_call(true)?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<f64, f64>(&mut self.store, func_name),
        )
        .with_context(|| format!("failed to resolve export `{func_name}` with signature (f64) -> f64"))?;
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

    /// Dynamically calls an exported function with any combination of `i32`, `i64`, `f32`
    /// and `f64` parameters and results (including multi-value results).
    ///
    /// The parameters are checked against the export's type before the call so mismatches
    /// produce a clear message; other value types (for example `v128` or references) are
    /// rejected.
    fn call_generic(&mut self, func_name: &str, args: &[Val]) -> Result<Vec<Val>> {
        self.prepare_call(true)?;
        let func = self
            .instance
            .get_func(&mut self.store, func_name)
            .ok_or_else(|| {
                anyhow!("failed to resolve export `{func_name}`: no exported function with that name")
            })?;
        let ty = func.ty(&self.store);
        let signature = describe_func_type(&ty);
        let params: Vec<ValType> = ty.params().collect();
        let results: Vec<ValType> = ty.results().collect();

        if params.len() != args.len() {
            bail!(
                "export `{func_name}` has signature {signature}, but {} argument(s) were supplied",
                args.len()
            );
        }
        for (index, (expected, supplied)) in params.iter().zip(args.iter()).enumerate() {
            let supplied_type = from_wasmtime(supplied.ty(&self.store))
                .with_context(|| format!("failed to inspect argument {index}"))?;
            // `ValType` does not implement `PartialEq`; its `Display` form is canonical.
            if supplied_type.to_string() != expected.to_string() {
                bail!(
                    "export `{func_name}` has signature {signature}, but argument {index} has type {supplied_type} (expected {expected})"
                );
            }
        }

        let mut results_buffer: Vec<Val> = Vec::with_capacity(results.len());
        for result in &results {
            results_buffer.push(default_val(result).with_context(|| {
                format!(
                    "export `{func_name}` ({signature}) uses a result type that is not supported by call(): `{result}` (only i32, i64, f32 and f64 are supported)"
                )
            })?);
        }

        match from_wasmtime(func.call(&mut self.store, args, &mut results_buffer)) {
            Ok(()) => Ok(results_buffer),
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
        self.exports.iter().any(|export| export.name == name)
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

        // 3. WASI `proc_exit(code)` unwound cleanly as a typed exception.
        if let Some(exit) = error.downcast_ref::<ProcExit>() {
            return anyhow::Error::new(GuestExit {
                function: func_name.to_owned(),
                code: exit.code,
            });
        }

        // 4. Host-function failures bubbled up from `invoke_java_host`.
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
/// Registers every Java host callback under its declared import name with the signature
/// selected by [`HostFunctionKind`], and registers minimal `wasi_snapshot_preview1`
/// imports when `enable_wasi` is `true`.
fn build_linker(
    engine: &Engine,
    host_functions: &[HostFunctionSpec],
    enable_wasi: bool,
) -> Result<Linker<StoreData>> {
    let mut linker: Linker<StoreData> = Linker::new(engine);
    if enable_wasi {
        register_wasi_preview1(&mut linker)?;
    }
    for spec in host_functions {
        let qualified_name = format!("{}.{}", spec.module, spec.name);
        let callback = spec.callback.clone();
        let name = qualified_name.clone();
        let registration: wasmtime::Result<&mut Linker<StoreData>> = match spec.kind {
            HostFunctionKind::Int2Int => linker.func_wrap(
                &spec.module,
                &spec.name,
                move |_caller: Caller<'_, StoreData>, a: i32, b: i32| -> wasmtime::Result<i32> {
                    invoke_java_i32_to_i32(&callback, &name, a, b)
                },
            ),
            HostFunctionKind::Long2Long => linker.func_wrap(
                &spec.module,
                &spec.name,
                move |_caller: Caller<'_, StoreData>, a: i64, b: i64| -> wasmtime::Result<i64> {
                    invoke_java_i64_to_i64(&callback, &name, a, b)
                },
            ),
            HostFunctionKind::Double2Double => linker.func_wrap(
                &spec.module,
                &spec.name,
                move |_caller: Caller<'_, StoreData>, a: f64, b: f64| -> wasmtime::Result<f64> {
                    invoke_java_f64_to_f64(&callback, &name, a, b)
                },
            ),
            HostFunctionKind::Int2Void => linker.func_wrap(
                &spec.module,
                &spec.name,
                move |_caller: Caller<'_, StoreData>, a: i32, b: i32| -> wasmtime::Result<()> {
                    invoke_java_i32_to_void(&callback, &name, a, b)
                },
            ),
            HostFunctionKind::Int2IntWithMemory => {
                let context = spec.context.clone().ok_or_else(|| {
                    load_failure(format!(
                        "host function `{qualified_name}` is missing its WasmHostContext object"
                    ))
                })?;
                linker.func_wrap(
                    &spec.module,
                    &spec.name,
                    move |mut caller: Caller<'_, StoreData>, a: i32, b: i32| -> wasmtime::Result<i32> {
                        let memory = caller
                            .get_export("memory")
                            .and_then(|export| export.into_memory())
                            .ok_or_else(|| {
                                wasmtime::Error::new(HostFailure {
                                    host_function: name.clone(),
                                    message: format!(
                                        "host function `{name}` requires the module to export linear memory `memory`"
                                    ),
                                })
                            })?;
                        let data = memory.data_mut(&mut caller);
                        let _guard = HostMemoryGuard::enter(data.as_mut_ptr(), data.len());
                        invoke_java_with_memory(&context, &callback, &name, a, b)
                    },
                )
            }
        };
        if let Err(error) = registration {
            return Err(load_failure(format!(
                "failed to register host function `{qualified_name}`: {:#}",
                anyhow::Error::from(error)
            )));
        }
    }
    Ok(linker)
}

/// Attaches the current thread to the JVM (cheap and non-detaching when already attached
/// as a native-method thread), runs `call`, and converts Java exceptions into a
/// [`HostFailure`] marker error so the guest call traps and surfaces as
/// `WasmHostException` on the Java side.
fn call_java<T>(
    qualified_name: &str,
    call: impl FnOnce(&mut JNIEnv) -> jni::errors::Result<T>,
) -> wasmtime::Result<T> {
    let failed = |message: String| {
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
    match call(&mut env) {
        Ok(value) => Ok(value),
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

/// Calls `WasmHostFunction.invoke(int, int)`.
fn invoke_java_i32_to_i32(
    callback: &GlobalRef,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<i32> {
    call_java(qualified_name, |env| {
        env.call_method(
            callback.as_obj(),
            "invoke",
            "(II)I",
            &[JValue::Int(a), JValue::Int(b)],
        )?
        .i()
    })
}

/// Calls `WasmHostFunctionLong.invoke(long, long)`.
fn invoke_java_i64_to_i64(
    callback: &GlobalRef,
    qualified_name: &str,
    a: i64,
    b: i64,
) -> wasmtime::Result<i64> {
    call_java(qualified_name, |env| {
        env.call_method(
            callback.as_obj(),
            "invoke",
            "(JJ)J",
            &[JValue::Long(a), JValue::Long(b)],
        )?
        .j()
    })
}

/// Calls `WasmHostFunctionDouble.invoke(double, double)`.
fn invoke_java_f64_to_f64(
    callback: &GlobalRef,
    qualified_name: &str,
    a: f64,
    b: f64,
) -> wasmtime::Result<f64> {
    call_java(qualified_name, |env| {
        env.call_method(
            callback.as_obj(),
            "invoke",
            "(DD)D",
            &[JValue::Double(a), JValue::Double(b)],
        )?
        .d()
    })
}

/// Calls `WasmHostFunctionVoid.invoke(int, int)`.
fn invoke_java_i32_to_void(
    callback: &GlobalRef,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<()> {
    call_java(qualified_name, |env| {
        env.call_method(
            callback.as_obj(),
            "invoke",
            "(II)V",
            &[JValue::Int(a), JValue::Int(b)],
        )?;
        Ok(())
    })
}

/// Calls `WasmHostFunctionWithMemory.invoke(WasmHostContext, int, int)`.
fn invoke_java_with_memory(
    context: &GlobalRef,
    callback: &GlobalRef,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<i32> {
    call_java(qualified_name, |env| {
        let context_object = context.as_obj();
        env.call_method(
            callback.as_obj(),
            "invoke",
            "(Ldev/wasmcore/WasmHostContext;II)I",
            &[JValue::Object(context_object), JValue::Int(a), JValue::Int(b)],
        )?
        .i()
    })
}

/// Default value used to preallocate the dynamic result buffer of [`WasmInstance::call_generic`].
fn default_val(ty: &ValType) -> Result<Val> {
    match ty {
        ValType::I32 => Ok(Val::I32(0)),
        ValType::I64 => Ok(Val::I64(0)),
        ValType::F32 => Ok(Val::F32(0)),
        ValType::F64 => Ok(Val::F64(0)),
        other => bail!("unsupported value type `{other}`"),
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
    wasi_config: Option<&WasiConfig>,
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

    let mut store = Store::new(
        engine,
        build_store_data(memory_limit_bytes, cancel_flag, wasi_config),
    );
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

    let linker = build_linker(engine, host_functions, wasi_config.is_some())?;
    let instance = from_wasmtime(linker.instantiate(&mut store, module)).map_err(|error| {
        load_failure(format!(
            "failed to instantiate WebAssembly module: {error:#}"
        ))
    })?;

    let (exports, imports) = describe_module(module);
    Ok(WasmInstance {
        store,
        instance,
        fuel_limit,
        timeout_ms,
        exports,
        imports,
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
    wasi_config: Option<&WasiConfig>,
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
        wasi_config,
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
    wasi_config: Option<&WasiConfig>,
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
        wasi_config,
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
    wasi_config: Option<&WasiConfig>,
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
        wasi_config,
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

fn drain_stdout_impl(handle: i64) -> Result<Vec<u8>> {
    with_instance(handle, |instance| {
        Ok(instance
            .store
            .data_mut()
            .wasi
            .as_mut()
            .map(WasiState::drain_stdout)
            .unwrap_or_default())
    })
}

fn drain_stderr_impl(handle: i64) -> Result<Vec<u8>> {
    with_instance(handle, |instance| {
        Ok(instance
            .store
            .data_mut()
            .wasi
            .as_mut()
            .map(WasiState::drain_stderr)
            .unwrap_or_default())
    })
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

fn call_long0_impl(handle: i64, func_name: &str) -> Result<i64> {
    with_instance(handle, |instance| instance.call_long0(func_name))
}

fn call_long1_impl(handle: i64, func_name: &str, a: i64) -> Result<i64> {
    with_instance(handle, |instance| instance.call_long1(func_name, a))
}

fn call_double0_impl(handle: i64, func_name: &str) -> Result<f64> {
    with_instance(handle, |instance| instance.call_double0(func_name))
}

fn call_double1_impl(handle: i64, func_name: &str, a: f64) -> Result<f64> {
    with_instance(handle, |instance| instance.call_double1(func_name, a))
}

fn call_double_impl(handle: i64, func_name: &str, a: f64, b: f64) -> Result<f64> {
    with_instance(handle, |instance| instance.call_double(func_name, a, b))
}

fn call_generic_impl(handle: i64, func_name: &str, args: &[Val]) -> Result<Vec<Val>> {
    with_instance(handle, |instance| instance.call_generic(func_name, args))
}

fn exports_impl(handle: i64) -> Result<Vec<ExternInfo>> {
    with_instance(handle, |instance| Ok(instance.exports.clone()))
}

fn imports_impl(handle: i64) -> Result<Vec<ExternInfo>> {
    with_instance(handle, |instance| Ok(instance.imports.clone()))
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

/// A WASI guest called `proc_exit(code)` while executing an exported function.
#[derive(Debug)]
struct GuestExit {
    function: String,
    code: i32,
}

impl fmt::Display for GuestExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly module exited with status code {} while calling `{}`",
            self.code, self.function
        )
    }
}

impl std::error::Error for GuestExit {}

fn throw_with_strings_and_int(
    env: &mut JNIEnv,
    class_name: &str,
    signature: &str,
    message: &str,
    function: &str,
    value: jint,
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
            JValue::Int(value),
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
    } else if let Some(exit) = error.downcast_ref::<GuestExit>() {
        throw_with_strings_and_int(
            env,
            EXIT_EXCEPTION_CLASS,
            "(Ljava/lang/String;Ljava/lang/String;I)V",
            &message,
            &exit.function,
            exit.code,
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
    kinds: &JIntArray,
    callbacks: &JObjectArray,
) -> Result<Vec<HostFunctionSpec>> {
    if modules.is_null() || names.is_null() || kinds.is_null() || callbacks.is_null() {
        bail!(
            "hostModules, hostNames, hostKinds and hostCallbacks must not be null (pass empty arrays when there are no host functions)"
        );
    }
    let module_count = env
        .get_array_length(modules)
        .context("failed to read the hostModules length")? as usize;
    let name_count = env
        .get_array_length(names)
        .context("failed to read the hostNames length")? as usize;
    let kind_count = env
        .get_array_length(kinds)
        .context("failed to read the hostKinds length")? as usize;
    let callback_count = env
        .get_array_length(callbacks)
        .context("failed to read the hostCallbacks length")? as usize;
    if module_count != name_count || name_count != kind_count || kind_count != callback_count {
        bail!(
            "hostModules, hostNames, hostKinds and hostCallbacks must have the same length (got {module_count}, {name_count}, {kind_count}, {callback_count})"
        );
    }
    let mut kind_codes = vec![0 as jint; kind_count];
    if kind_count > 0 {
        env.get_int_array_region(kinds, 0, &mut kind_codes)
            .context("failed to read hostKinds")?;
    }

    let mut specs = Vec::with_capacity(module_count);
    for index in 0..module_count {
        let index = jsize::try_from(index).context("too many host functions")?;
        let module = read_string_element(env, modules, index, "hostModules")?;
        let name = read_string_element(env, names, index, "hostNames")?;
        let kind = HostFunctionKind::from_wire(kind_codes[index as usize])?;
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
        let context = if kind == HostFunctionKind::Int2IntWithMemory {
            let context_class = env
                .find_class("dev/wasmcore/WasmHostContext")
                .context("failed to find dev.wasmcore.WasmHostContext")?;
            let context_object = env
                .new_object(context_class, "()V", &[])
                .with_context(|| {
                    format!("failed to create a WasmHostContext for host function `{module}.{name}`")
                })?;
            Some(env.new_global_ref(&context_object).with_context(|| {
                format!("failed to pin the WasmHostContext for host function `{module}.{name}`")
            })?)
        } else {
            None
        };
        specs.push(HostFunctionSpec {
            module,
            name,
            kind,
            callback,
            context,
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

/// Encodes export/import metadata as `module\tname\tkind\tsignature` strings.
fn encode_externs(entries: &[ExternInfo]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| {
            format!(
                "{}\t{}\t{}\t{}",
                entry.module, entry.name, entry.kind, entry.signature
            )
        })
        .collect()
}

/// Creates a Java `String[]` from Rust strings.
fn java_string_array(env: &mut JNIEnv, lines: &[String]) -> Result<jobjectArray> {
    let string_class = env
        .find_class("java/lang/String")
        .context("failed to find java.lang.String")?;
    let array = env
        .new_object_array(lines.len() as jsize, string_class, JObject::null())
        .context("failed to allocate a Java String[]")?;
    for (index, line) in lines.iter().enumerate() {
        let text = env
            .new_string(line)
            .with_context(|| format!("failed to create Java string {index}"))?;
        env.set_object_array_element(&array, index as jsize, &text)
            .with_context(|| format!("failed to store Java string {index}"))?;
    }
    Ok(array.into_raw())
}

/// Reads the `Object[]` argument of `callGeneric` into Wasmtime values.
///
/// Accepted Java types: `Integer` (i32), `Long` (i64), `Float` (f32), `Double` (f64).
fn read_generic_args(env: &mut JNIEnv, args: &JObjectArray) -> Result<Vec<Val>> {
    if args.is_null() {
        bail!("args must not be null");
    }
    let length = env
        .get_array_length(args)
        .context("failed to read the args length")?;
    let integer_class = env
        .find_class("java/lang/Integer")
        .context("failed to find java.lang.Integer")?;
    let long_class = env
        .find_class("java/lang/Long")
        .context("failed to find java.lang.Long")?;
    let float_class = env
        .find_class("java/lang/Float")
        .context("failed to find java.lang.Float")?;
    let double_class = env
        .find_class("java/lang/Double")
        .context("failed to find java.lang.Double")?;

    let mut values = Vec::with_capacity(length.max(0) as usize);
    for index in 0..length {
        let element = env
            .get_object_array_element(args, index)
            .with_context(|| format!("failed to read args[{index}]"))?;
        if element.is_null() {
            bail!("argument {index} is null (expected Integer, Long, Float or Double)");
        }
        let value = if env.is_instance_of(&element, &integer_class).unwrap_or(false) {
            Val::I32(
                env.call_method(&element, "intValue", "()I", &[])
                    .with_context(|| format!("failed to unbox argument {index} as Integer"))?
                    .i()
                    .with_context(|| format!("argument {index} is not an Integer"))?,
            )
        } else if env.is_instance_of(&element, &long_class).unwrap_or(false) {
            Val::I64(
                env.call_method(&element, "longValue", "()J", &[])
                    .with_context(|| format!("failed to unbox argument {index} as Long"))?
                    .j()
                    .with_context(|| format!("argument {index} is not a Long"))?,
            )
        } else if env.is_instance_of(&element, &float_class).unwrap_or(false) {
            Val::F32(
                env.call_method(&element, "floatValue", "()F", &[])
                    .with_context(|| format!("failed to unbox argument {index} as Float"))?
                    .f()
                    .with_context(|| format!("argument {index} is not a Float"))?
                    .to_bits(),
            )
        } else if env.is_instance_of(&element, &double_class).unwrap_or(false) {
            Val::F64(
                env.call_method(&element, "doubleValue", "()D", &[])
                    .with_context(|| format!("failed to unbox argument {index} as Double"))?
                    .d()
                    .with_context(|| format!("argument {index} is not a Double"))?
                    .to_bits(),
            )
        } else {
            bail!("argument {index} has an unsupported type (expected Integer, Long, Float or Double)");
        };
        values.push(value);
    }
    Ok(values)
}

/// Boxes Wasmtime result values into a Java `Object[]` (`Integer`, `Long`, `Float`, `Double`).
fn box_java_results(env: &mut JNIEnv, results: &[Val]) -> Result<jobjectArray> {
    let object_class = env
        .find_class("java/lang/Object")
        .context("failed to find java.lang.Object")?;
    let integer_class = env
        .find_class("java/lang/Integer")
        .context("failed to find java.lang.Integer")?;
    let long_class = env
        .find_class("java/lang/Long")
        .context("failed to find java.lang.Long")?;
    let float_class = env
        .find_class("java/lang/Float")
        .context("failed to find java.lang.Float")?;
    let double_class = env
        .find_class("java/lang/Double")
        .context("failed to find java.lang.Double")?;

    let array = env
        .new_object_array(results.len() as jsize, object_class, JObject::null())
        .context("failed to allocate a Java Object[]")?;
    for (index, value) in results.iter().enumerate() {
        let boxed: JObject = match value {
            Val::I32(v) => env
                .call_static_method(&integer_class, "valueOf", "(I)Ljava/lang/Integer;", &[JValue::Int(*v)])
                .and_then(|value| value.l())
                .with_context(|| format!("failed to box result {index} as Integer"))?,
            Val::I64(v) => env
                .call_static_method(&long_class, "valueOf", "(J)Ljava/lang/Long;", &[JValue::Long(*v)])
                .and_then(|value| value.l())
                .with_context(|| format!("failed to box result {index} as Long"))?,
            Val::F32(bits) => env
                .call_static_method(
                    &float_class,
                    "valueOf",
                    "(F)Ljava/lang/Float;",
                    &[JValue::Float(f32::from_bits(*bits))],
                )
                .and_then(|value| value.l())
                .with_context(|| format!("failed to box result {index} as Float"))?,
            Val::F64(bits) => env
                .call_static_method(
                    &double_class,
                    "valueOf",
                    "(D)Ljava/lang/Double;",
                    &[JValue::Double(f64::from_bits(*bits))],
                )
                .and_then(|value| value.l())
                .with_context(|| format!("failed to box result {index} as Double"))?,
            other => bail!("unsupported result value type: {other:?}"),
        };
        env.set_object_array_element(&array, index as jsize, &boxed)
            .with_context(|| format!("failed to store result {index}"))?;
    }
    Ok(array.into_raw())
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
fn read_wasi_config(
    env: &mut JNIEnv,
    enabled: jboolean,
    args: &JObjectArray,
    env_keys: &JObjectArray,
    env_values: &JObjectArray,
    capture_output: jboolean,
    max_output_bytes: jint,
    allow_clock: jboolean,
    allow_random: jboolean,
) -> Result<Option<WasiConfig>> {
    if enabled == JNI_FALSE {
        return Ok(None);
    }
    let max_output = usize::try_from(max_output_bytes)
        .map_err(|_| anyhow!("maxOutputBytes must not be negative, got {max_output_bytes}"))?;

    let mut parsed_args = Vec::new();
    if !args.is_null() {
        let len = env
            .get_array_length(args)
            .context("failed to read wasiArgs length")?;
        parsed_args.reserve(len as usize);
        for index in 0..len {
            parsed_args.push(read_string_element(env, args, index, "wasiArgs")?);
        }
    }

    let mut parsed_env = Vec::new();
    if !env_keys.is_null() || !env_values.is_null() {
        if env_keys.is_null() || env_values.is_null() {
            bail!("wasiEnvKeys and wasiEnvValues must both be null or both be non-null");
        }
        let key_len = env
            .get_array_length(env_keys)
            .context("failed to read wasiEnvKeys length")?;
        let val_len = env
            .get_array_length(env_values)
            .context("failed to read wasiEnvValues length")?;
        if key_len != val_len {
            bail!(
                "wasiEnvKeys and wasiEnvValues must have the same length (got {key_len}, {val_len})"
            );
        }
        parsed_env.reserve(key_len as usize);
        for index in 0..key_len {
            let key = read_string_element(env, env_keys, index, "wasiEnvKeys")?;
            let value = read_string_element(env, env_values, index, "wasiEnvValues")?;
            if key.is_empty() || key.contains('=') {
                bail!("invalid WASI environment variable key: `{key}`");
            }
            parsed_env.push((key, value));
        }
    }

    Ok(Some(WasiConfig {
        args: parsed_args,
        env: parsed_env,
        capture_output: capture_output != JNI_FALSE,
        max_output_bytes: max_output,
        allow_clock: allow_clock != JNI_FALSE,
        allow_random: allow_random != JNI_FALSE,
    }))
}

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
    host_kinds: JIntArray<'local>,
    host_callbacks: JObjectArray<'local>,
    wasi_enabled: jboolean,
    wasi_args: JObjectArray<'local>,
    wasi_env_keys: JObjectArray<'local>,
    wasi_env_values: JObjectArray<'local>,
    wasi_capture_output: jboolean,
    wasi_max_output_bytes: jint,
    wasi_allow_clock: jboolean,
    wasi_allow_random: jboolean,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        // Capture the JavaVM before any host closure can run.
        let _ = java_vm(env)?;
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        let host_functions =
            read_host_functions(env, &host_modules, &host_names, &host_kinds, &host_callbacks)?;
        let wasi_config = read_wasi_config(
            env,
            wasi_enabled,
            &wasi_args,
            &wasi_env_keys,
            &wasi_env_values,
            wasi_capture_output,
            wasi_max_output_bytes,
            wasi_allow_clock,
            wasi_allow_random,
        )?;
        load_impl(
            &bytes,
            fuel_limit,
            timeout_ms,
            memory_limit,
            max_module_bytes,
            &host_functions,
            wasi_config.as_ref(),
        )
    })
}

/// `static native boolean reload(...)`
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
    host_kinds: JIntArray<'local>,
    host_callbacks: JObjectArray<'local>,
    wasi_enabled: jboolean,
    wasi_args: JObjectArray<'local>,
    wasi_env_keys: JObjectArray<'local>,
    wasi_env_values: JObjectArray<'local>,
    wasi_capture_output: jboolean,
    wasi_max_output_bytes: jint,
    wasi_allow_clock: jboolean,
    wasi_allow_random: jboolean,
) -> jboolean {
    jni_guard(&mut env, JNI_FALSE, |env| {
        let _ = java_vm(env)?;
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        let host_functions =
            read_host_functions(env, &host_modules, &host_names, &host_kinds, &host_callbacks)?;
        let wasi_config = read_wasi_config(
            env,
            wasi_enabled,
            &wasi_args,
            &wasi_env_keys,
            &wasi_env_values,
            wasi_capture_output,
            wasi_max_output_bytes,
            wasi_allow_clock,
            wasi_allow_random,
        )?;
        Ok(
            if reload_impl(
                handle,
                &bytes,
                fuel_limit,
                timeout_ms,
                memory_limit,
                max_module_bytes,
                &host_functions,
                wasi_config.as_ref(),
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
    host_kinds: JIntArray<'local>,
    host_callbacks: JObjectArray<'local>,
    wasi_enabled: jboolean,
    wasi_args: JObjectArray<'local>,
    wasi_env_keys: JObjectArray<'local>,
    wasi_env_values: JObjectArray<'local>,
    wasi_capture_output: jboolean,
    wasi_max_output_bytes: jint,
    wasi_allow_clock: jboolean,
    wasi_allow_random: jboolean,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        let _ = java_vm(env)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let host_functions =
            read_host_functions(env, &host_modules, &host_names, &host_kinds, &host_callbacks)?;
        let wasi_config = read_wasi_config(
            env,
            wasi_enabled,
            &wasi_args,
            &wasi_env_keys,
            &wasi_env_values,
            wasi_capture_output,
            wasi_max_output_bytes,
            wasi_allow_clock,
            wasi_allow_random,
        )?;
        instantiate_compiled_impl(
            compiled_handle,
            fuel_limit,
            timeout_ms,
            memory_limit,
            &host_functions,
            wasi_config.as_ref(),
        )
    })
}

/// `static native byte[] drainStdout(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_drainStdout<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let bytes = drain_stdout_impl(handle)?;
        Ok(env
            .byte_array_from_slice(&bytes)
            .context("failed to allocate stdout byte[]")?
            .into_raw())
    })
}

/// `static native byte[] drainStderr(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_drainStderr<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let bytes = drain_stderr_impl(handle)?;
        Ok(env
            .byte_array_from_slice(&bytes)
            .context("failed to allocate stderr byte[]")?
            .into_raw())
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

/// `static native long callLong0(long handle, String funcName)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callLong0<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
) -> jlong {
    jni_guard(&mut env, 0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_long0_impl(handle, &func_name)
    })
}

/// `static native long callLong1(long handle, String funcName, long a)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callLong1<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    a: jlong,
) -> jlong {
    jni_guard(&mut env, 0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_long1_impl(handle, &func_name, a)
    })
}

/// `static native double callDouble0(long handle, String funcName)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callDouble0<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
) -> jdouble {
    jni_guard(&mut env, 0.0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_double0_impl(handle, &func_name)
    })
}

/// `static native double callDouble1(long handle, String funcName, double a)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callDouble1<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    a: jdouble,
) -> jdouble {
    jni_guard(&mut env, 0.0, |env| {
        let func_name = read_string(env, &func_name)?;
        call_double1_impl(handle, &func_name, a)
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

/// `static native Object[] callGeneric(long handle, String funcName, Object[] args)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callGeneric<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    args: JObjectArray<'local>,
) -> jobjectArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let func_name = read_string(env, &func_name)?;
        let args = read_generic_args(env, &args)?;
        let results = call_generic_impl(handle, &func_name, &args)?;
        box_java_results(env, &results)
    })
}

/// `static native String[] exports(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_exports<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jobjectArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let entries = exports_impl(handle)?;
        java_string_array(env, &encode_externs(&entries))
    })
}

/// `static native String[] imports(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_imports<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jobjectArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let entries = imports_impl(handle)?;
        java_string_array(env, &encode_externs(&entries))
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

/// `static native byte[] hostReadMemory(int offset, int length)`
///
/// Used by `dev.wasmcore.WasmHostContext` from inside a memory-aware host callback.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_hostReadMemory<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    offset: jint,
    length: jint,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let bytes = host_read_memory_impl(offset, length)?;
        let array = env
            .byte_array_from_slice(&bytes)
            .context("failed to copy host memory bytes into the JVM")?;
        Ok(array.into_raw())
    })
}

/// `static native void hostWriteMemory(int offset, byte[] data)`
///
/// Used by `dev.wasmcore.WasmHostContext` from inside a memory-aware host callback.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_hostWriteMemory<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    offset: jint,
    data: JByteArray<'local>,
) {
    jni_guard(&mut env, (), |env| {
        let bytes = read_bytes(env, &data)?;
        host_write_memory_impl(offset, &bytes)
    })
}

/// `static native long hostMemorySize()`
///
/// Used by `dev.wasmcore.WasmHostContext` from inside a memory-aware host callback.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_hostMemorySize<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jlong {
    jni_guard(&mut env, 0, |_env| {
        let size = host_memory_size_impl()?;
        jlong::try_from(size).context("linear memory is too large for a Java long")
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

    const MORE_SHAPES_WAT: &str = r#"(module
        (func (export "big") (result i64)
            i64.const 1234567890123)
        (func (export "inc64") (param i64) (result i64)
            (i64.add (local.get 0) (i64.const 1)))
        (func (export "double_it") (param f64) (result f64)
            (f64.add (local.get 0) (local.get 0)))
        (func (export "half") (result f64)
            f64.const 2.5)
        (func (export "swap") (param i32 i64 f32 f64) (result f64 i64)
            local.get 3
            local.get 1)
        (func (export "sum_mixed") (param i32 i64) (result i64)
            (i64.add (i64.extend_i32_s (local.get 0)) (local.get 1))))"#;

    fn load(bytes: &[u8]) -> i64 {
        load_impl(
            bytes,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
            None,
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
            &[],
            None,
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
            None,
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
            &[],
            None,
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
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None)
            .unwrap();
        let error = call_int_impl(handle, "spin", 0, 0).unwrap_err();
        let fuel = error.downcast_ref::<FuelExhausted>().unwrap();
        assert_eq!(fuel.limit, 1_000);
        assert!(error.to_string().contains("limit of 1000 units"), "{error}");

        // Other calls still start from the same (small) budget and succeed.
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        unload_impl(handle);

        // A zero budget is rejected before instantiation.
        let error = load_impl(TYPED_WAT.as_bytes(), 0, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None).unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some(), "{error:#}");
        assert!(format!("{error:#}").contains("fuelLimit"), "{error:#}");
    }

    #[test]
    fn wall_clock_timeout_interrupts_runaway_guests() {
        // Huge fuel budget so that only the wall-clock timeout can stop the loop.
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000_000_000_000, 120, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None)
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
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000_000_000_000, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None)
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
        let handle = load_impl(MEMORY_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, 64 * 1024, DEFAULT_MAX_MODULE_BYTES, &[], None)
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
        let error = load_impl(two_pages.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, 64 * 1024, DEFAULT_MAX_MODULE_BYTES, &[], None).unwrap_err();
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
        let error = load_impl(b"\0asm not really", DEFAULT_FUEL_PER_CALL, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None)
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
        let error = load_impl(IMPORT_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None)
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
        let mut store = Store::new(engine, build_store_data(DEFAULT_MEMORY_LIMIT_BYTES, cancel_flag, None));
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
            None,
        )
        .unwrap();
        let second = instantiate_compiled_impl(
            compiled,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            &[],
            None,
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
            None,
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
            None,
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
            None,
        )
        .unwrap();
        assert_eq!(call_int_impl(loaded, "add", 1, 2).unwrap(), 3);
        unload_impl(loaded);
    }

    #[test]
    fn zero_and_one_argument_long_and_double_calls_work() {
        let handle = load(MORE_SHAPES_WAT.as_bytes());

        assert_eq!(call_long0_impl(handle, "big").unwrap(), 1_234_567_890_123);
        assert_eq!(call_long1_impl(handle, "inc64", 41).unwrap(), 42);
        assert_eq!(call_double0_impl(handle, "half").unwrap(), 2.5);
        assert_eq!(call_double1_impl(handle, "double_it", 1.5).unwrap(), 3.0);

        let error = format!("{:#}", call_long0_impl(handle, "inc64").unwrap_err());
        assert!(error.contains("() -> i64"), "{error}");
        let error = format!("{:#}", call_long1_impl(handle, "big", 1).unwrap_err());
        assert!(error.contains("(i64) -> i64"), "{error}");
        let error = format!("{:#}", call_double0_impl(handle, "double_it").unwrap_err());
        assert!(error.contains("() -> f64"), "{error}");
        let error = format!("{:#}", call_double1_impl(handle, "half", 1.0).unwrap_err());
        assert!(error.contains("(f64) -> f64"), "{error}");
        unload_impl(handle);
    }

    #[test]
    fn generic_calls_support_mixed_types_and_multi_value_results() {
        let handle = load(MORE_SHAPES_WAT.as_bytes());

        // (i32, i64) -> i64
        let results = call_generic_impl(handle, "sum_mixed", &[Val::I32(40), Val::I64(2)]).unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0], Val::I64(42)));

        // (i32, i64, f32, f64) -> (f64, i64): multi-value result order is preserved.
        let results = call_generic_impl(
            handle,
            "swap",
            &[
                Val::I32(1),
                Val::I64(99),
                Val::F32(1.5f32.to_bits()),
                Val::F64(2.5f64.to_bits()),
            ],
        )
        .unwrap();
        assert_eq!(results.len(), 2);
        assert!(matches!(results[0], Val::F64(bits) if bits == 2.5f64.to_bits()));
        assert!(matches!(results[1], Val::I64(99)));

        // Wrong argument count / types are reported clearly.
        let error = format!(
            "{:#}",
            call_generic_impl(handle, "sum_mixed", &[Val::I32(1)]).unwrap_err()
        );
        assert!(error.contains("has signature (i32, i64) -> i64"), "{error}");
        assert!(error.contains("1 argument(s) were supplied"), "{error}");
        let error = format!(
            "{:#}",
            call_generic_impl(handle, "sum_mixed", &[Val::I64(1), Val::I64(2)]).unwrap_err()
        );
        assert!(error.contains("argument 0 has type i64 (expected i32)"), "{error}");
        let error = format!("{:#}", call_generic_impl(handle, "missing", &[]).unwrap_err());
        assert!(error.contains("missing"), "{error}");

        // Traps keep their classification.
        let trap_handle = load(TRAP_WAT.as_bytes());
        let error = call_generic_impl(trap_handle, "div", &[Val::I32(1), Val::I32(0)]).unwrap_err();
        assert_eq!(
            error.downcast_ref::<GuestTrap>().unwrap().kind,
            "INTEGER_DIVIDE_BY_ZERO"
        );
        unload_impl(trap_handle);
        unload_impl(handle);
    }

    #[test]
    fn export_and_import_metadata_is_described() {
        let (exports, imports) =
            describe_module(&Module::new(engine().unwrap(), ECHO_WAT.as_bytes()).unwrap());
        assert!(imports.is_empty());
        let echo = exports.iter().find(|entry| entry.name == "echo").unwrap();
        assert_eq!(echo.kind, "function");
        assert_eq!(echo.signature, "(i32, i32) -> i64");
        let memory = exports.iter().find(|entry| entry.name == "memory").unwrap();
        assert_eq!(memory.kind, "memory");
        assert!(memory.signature.contains("min=1 pages"), "{}", memory.signature);
        assert!(exports
            .iter()
            .any(|entry| entry.name == "wasmcore_alloc" && entry.signature == "(i32) -> i32"));

        // Imports are described with their module, name and signature.
        let (import_exports, import_imports) =
            describe_module(&Module::new(engine().unwrap(), IMPORT_WAT.as_bytes()).unwrap());
        assert_eq!(import_imports.len(), 1);
        assert_eq!(import_imports[0].module, "env");
        assert_eq!(import_imports[0].name, "host_add");
        assert_eq!(import_imports[0].kind, "function");
        assert_eq!(import_imports[0].signature, "(i32, i32) -> i32");
        assert!(import_exports
            .iter()
            .any(|entry| entry.name == "call_host" && entry.signature == "(i32, i32) -> i32"));

        // The instance-level helpers work for a loaded module too.
        let handle = load(ECHO_WAT.as_bytes());
        assert!(exports_impl(handle)
            .unwrap()
            .iter()
            .any(|entry| entry.name == "memory" && entry.kind == "memory"));
        assert!(imports_impl(handle).unwrap().is_empty());
        unload_impl(handle);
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
