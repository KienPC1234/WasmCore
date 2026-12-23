//! WasmCore native runtime.
//!
//! A small `cdylib` that embeds [Wasmtime] and exposes a handle-based JNI surface to
//! `dev.wasmcore.internal.NativeBindings` in the Java library. Java never sees a native
//! pointer: modules are addressed through opaque `i64` handles.
//!
//! # Design
//!
//! * Two shared engines support fuel-metered and unlimited execution. Both enable epoch
//!   interruption for wall-clock deadlines and cooperative cancellation.
//! * Active modules live in a global, 32-shard `ShardedMap<InstanceSlot>`. The shard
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
//! * **Timeout and cancellation**: a single background ticker increments both engine epochs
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
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use jni::objects::{
    JByteArray, JByteBuffer, JClass, JIntArray, JObject, JObjectArray, JString, JThrowable,
};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jdouble, jint, jlong, jobjectArray, jsize};
use jni::refs::{Global, IntoAuto, Reference};
use jni::{Env, EnvUnowned, JValue, JValueOwned, JavaVM};
use wasmtime::{
    Caller, Config, Engine, ExternType, FuncType, Instance, Linker, Memory, Module, OptLevel, Store,
    StoreLimits, StoreLimitsBuilder, Trap, TypedFunc, UpdateDeadline, Val, ValType,
};

mod cache;
mod jni_metadata;
mod wasi;

use std::path::Path;

use crate::cache::compile_with_optional_cache;
use crate::jni_metadata::{JNI, Metadata, metadata};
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

/// Power-of-two shard count for native handle tables to avoid global lock contention.
const HANDLE_SHARDS: usize = 32;

/// Shared engines indexed by `[metered as usize][debug_info as usize]`.
/// Keeps release and debug-info engines completely isolated.
static ENGINES: [[OnceLock<Result<Engine, String>>; 2]; 2] = [
    [OnceLock::new(), OnceLock::new()],
    [OnceLock::new(), OnceLock::new()],
];

/// Guards that the demand-driven epoch ticker thread is spawned at most once.
static EPOCH_TICKER: OnceLock<Result<(), String>> = OnceLock::new();

/// Number of currently executing guest calls with a wall-clock timeout.
/// When zero, the epoch ticker thread parks on `TICKER_NOTIFY` with zero wakeups.
static ACTIVE_TIMED_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Notification pair used to wake the parked epoch ticker thread when a timed call starts.
static TICKER_NOTIFY: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

/// Fixed power-of-two sharded map: `handle -> Arc<V>`.
///
/// Lookups hold a single shard read lock only long enough to clone the `Arc`.
/// Removals return the `Arc` so heavy drops happen outside every lock.
struct ShardedMap<V> {
    shards: [RwLock<HashMap<i64, Arc<V>>>; HANDLE_SHARDS],
}

impl<V> ShardedMap<V> {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(HashMap::new())),
        }
    }

    #[inline]
    fn shard_index(handle: i64) -> usize {
        // Fibonacci hash mixes sequential monotonic handles evenly across all 32 shards.
        ((handle as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 59) as usize
    }

    #[inline]
    fn read_shard(&self, handle: i64) -> RwLockReadGuard<'_, HashMap<i64, Arc<V>>> {
        self.shards[Self::shard_index(handle)]
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[inline]
    fn write_shard(&self, handle: i64) -> RwLockWriteGuard<'_, HashMap<i64, Arc<V>>> {
        self.shards[Self::shard_index(handle)]
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get_cloned(&self, handle: i64) -> Option<Arc<V>> {
        self.read_shard(handle).get(&handle).cloned()
    }

    fn insert(&self, handle: i64, value: Arc<V>) {
        self.write_shard(handle).insert(handle, value);
    }

    fn remove(&self, handle: i64) -> Option<Arc<V>> {
        self.write_shard(handle).remove(&handle)
    }
}

/// Sharded handle table: `handle -> Arc<InstanceSlot>`.
static INSTANCES: OnceLock<ShardedMap<InstanceSlot>> = OnceLock::new();

/// Sharded compiled-module table: `compiled handle -> Arc<CompiledEntry>`.
static COMPILED_MODULES: OnceLock<ShardedMap<CompiledEntry>> = OnceLock::new();

/// Source of opaque module handles (shared by instances and compiled modules). Handles
/// are never reused, so a stale handle can never accidentally address a newer module.
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

fn ticker_notify() -> &'static (Mutex<bool>, Condvar) {
    TICKER_NOTIFY.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn wake_epoch_ticker() {
    let (lock, cvar) = ticker_notify();
    let mut pending = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *pending = true;
    cvar.notify_one();
}

fn bump_engine_epoch(metered: bool, debug_info: bool) {
    if let Some(Ok(engine)) = ENGINES[usize::from(metered)][usize::from(debug_info)].get() {
        engine.increment_epoch();
    }
}

fn bump_all_epochs() {
    for row in &ENGINES {
        for slot in row {
            if let Some(Ok(engine)) = slot.get() {
                engine.increment_epoch();
            }
        }
    }
}

/// RAII guard registering an active timed call so the demand-driven epoch ticker
/// runs only while at least one call has a wall-clock timeout configured.
struct TimedCallGuard {
    active: bool,
}

impl TimedCallGuard {
    #[inline]
    fn enter(has_timeout: bool) -> Self {
        if has_timeout && ACTIVE_TIMED_CALLS.fetch_add(1, Ordering::AcqRel) == 0 {
            wake_epoch_ticker();
        }
        Self { active: has_timeout }
    }
}

impl Drop for TimedCallGuard {
    #[inline]
    fn drop(&mut self) {
        if self.active {
            ACTIVE_TIMED_CALLS.fetch_sub(1, Ordering::Release);
        }
    }
}

type GlobalObject = Global<JObject<'static>>;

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
    /// Dynamic signature (0..8 params, 0..4 results) — `WasmDynamicHostFunction`.
    Dynamic,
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
            5 => Ok(Self::Dynamic),
            other => bail!("unknown host function kind: {other}"),
        }
    }
}

/// A Java host callback exposed to a guest module under `module.name`.
struct HostFunctionSpec {
    module: String,
    name: String,
    kind: HostFunctionKind,
    callback: Arc<GlobalObject>,
    /// For memory-aware and dynamic host functions: the `WasmHostContext` object passed
    /// to the Java callback as its first argument.
    context: Option<Arc<GlobalObject>>,
    /// For [`HostFunctionKind::Dynamic`]: declared parameter types.
    param_types: Vec<ValType>,
    /// For [`HostFunctionKind::Dynamic`]: declared result types.
    result_types: Vec<ValType>,
}

const MAX_DYNAMIC_PARAMS: usize = 8;
const MAX_DYNAMIC_RESULTS: usize = 4;

fn decode_val_types(sig: &str, max_len: usize, label: &str) -> Result<Vec<ValType>> {
    if sig.len() > max_len {
        bail!("{label} supports at most {max_len} value types, got {}", sig.len());
    }
    let mut out = Vec::with_capacity(sig.len());
    for ch in sig.chars() {
        let ty = match ch {
            'i' => ValType::I32,
            'l' => ValType::I64,
            'f' => ValType::F32,
            'd' => ValType::F64,
            other => bail!("unknown WasmValType code `{other}` in {label}"),
        };
        out.push(ty);
    }
    Ok(out)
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

    fn clear() -> Self {
        let previous = HOST_MEMORY.with(|cell| cell.replace(None));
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

fn read_memory_region(memory: &[u8], offset: i32, length: i32) -> Result<&[u8]> {
    let length = usize::try_from(length)
        .map_err(|_| anyhow!("read length must not be negative, got {length}"))?;
    let start = offset as u32 as usize;
    let end = start.checked_add(length).context("memory read range overflow")?;
    memory.get(start..end).ok_or_else(|| anyhow!(
        "memory range {start}..{end} is out of bounds (linear memory is {} bytes)",
        memory.len()
    ))
}

fn write_memory_region(memory: &mut [u8], offset: i32, length: usize) -> Result<&mut [u8]> {
    let start = offset as u32 as usize;
    let end = start.checked_add(length).context("memory write range overflow")?;
    let memory_len = memory.len();
    memory.get_mut(start..end).ok_or_else(|| anyhow!(
        "memory range {start}..{end} is out of bounds (linear memory is {memory_len} bytes)"
    ))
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

fn val_types_equal(left: &ValType, right: &ValType) -> bool {
    matches!(
        (left, right),
        (ValType::I32, ValType::I32)
            | (ValType::I64, ValType::I64)
            | (ValType::F32, ValType::F32)
            | (ValType::F64, ValType::F64)
    )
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
    metered: bool,
    debug_info: bool,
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

const MAX_BACKTRACE_FRAMES: usize = 24;
const MAX_BACKTRACE_BYTES: usize = 4096;

/// Extracts and bounds a formatted Wasmtime backtrace from a trap error.
fn format_wasm_backtrace(error: &anyhow::Error) -> String {
    let Some(bt) = error.downcast_ref::<wasmtime::WasmBacktrace>() else {
        return String::new();
    };
    let frames = bt.frames();
    if frames.is_empty() {
        return String::new();
    }
    let mut out = String::from("\nwasm backtrace:");
    for (i, frame) in frames.iter().take(MAX_BACKTRACE_FRAMES).enumerate() {
        let name = frame.func_name().unwrap_or("<unknown>");
        let module = frame.module().name().unwrap_or("<module>");
        let line = match frame.func_offset() {
            Some(off) => format!("\n  #{i}: {module}!{name}+0x{off:x}"),
            None => format!("\n  #{i}: {module}!{name}"),
        };
        if out.len() + line.len() > MAX_BACKTRACE_BYTES {
            out.push_str("\n  ... (backtrace truncated)");
            break;
        }
        out.push_str(&line);
    }
    if frames.len() > MAX_BACKTRACE_FRAMES && !out.contains("truncated") {
        let remaining = frames.len() - MAX_BACKTRACE_FRAMES;
        out.push_str(&format!("\n  ... ({remaining} more frames truncated)"));
    }
    out
}

/// A wasm trap raised by the guest (other than fuel exhaustion / timeout / cancel).
#[derive(Debug)]
struct GuestTrap {
    function: String,
    trap: Trap,
    kind: &'static str,
    backtrace: String,
}

impl fmt::Display for GuestTrap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WebAssembly trap while calling `{}`: {}{}",
            self.function, self.trap, self.backtrace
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
struct ResolvedFunc {
    name: String,
    call: ResolvedCall,
}

enum ResolvedCall {
    Void(TypedFunc<(), ()>),
    Int0(TypedFunc<(), i32>),
    Int1(TypedFunc<i32, i32>),
    Int2(TypedFunc<(i32, i32), i32>),
    Long0(TypedFunc<(), i64>),
    Long1(TypedFunc<i64, i64>),
    Long2(TypedFunc<(i64, i64), i64>),
    Double0(TypedFunc<(), f64>),
    Double1(TypedFunc<f64, f64>),
    Double2(TypedFunc<(f64, f64), f64>),
    Bytes(TypedFunc<(i32, i32), i64>),
}

#[derive(Clone, Copy)]
enum FunctionTarget<'a> {
    Name(&'a str),
    Id(jlong),
}

struct WasmInstance {
    store: Store<StoreData>,
    instance: Instance,
    generation: u32,
    resolved: Vec<ResolvedFunc>,
    memory: Option<Memory>,
    allocator: Option<TypedFunc<i32, i32>>,
    /// Fuel budget refilled before each call (configured per module from Java).
    fuel_limit: u64,
    /// Fuel consumed by the most recent guest call (`0` before the first call).
    last_consumed_fuel: u64,
    /// Wall-clock timeout per call in milliseconds; `0` disables the timeout.
    timeout_ms: u64,
    /// Sorted export descriptions of the module (`hasExport`, `exports()`).
    exports: Vec<ExternInfo>,
    /// Sorted import descriptions of the module (`imports()`).
    imports: Vec<ExternInfo>,
}

impl WasmInstance {
    fn resolve_function(&mut self, name: String) -> Result<jlong> {
        if let Some(index) = self.resolved.iter().position(|entry| entry.name == name) {
            return Ok(self.function_id(index as u32));
        }

        let func = self
            .instance
            .get_func(&mut self.store, &name)
            .with_context(|| format!("module does not export a function named {name:?}"))?;
        let ty = func.ty(&self.store);
        let params: Vec<_> = ty.params().collect();
        let results: Vec<_> = ty.results().collect();
        use ValType::{F64, I32, I64};
        let call = match (params.as_slice(), results.as_slice()) {
            ([], []) => ResolvedCall::Void(from_wasmtime(func.typed(&self.store))?),
            ([], [I32]) => ResolvedCall::Int0(from_wasmtime(func.typed(&self.store))?),
            ([I32], [I32]) => ResolvedCall::Int1(from_wasmtime(func.typed(&self.store))?),
            ([I32, I32], [I32]) => ResolvedCall::Int2(from_wasmtime(func.typed(&self.store))?),
            ([], [I64]) => ResolvedCall::Long0(from_wasmtime(func.typed(&self.store))?),
            ([I64], [I64]) => ResolvedCall::Long1(from_wasmtime(func.typed(&self.store))?),
            ([I64, I64], [I64]) => ResolvedCall::Long2(from_wasmtime(func.typed(&self.store))?),
            ([], [F64]) => ResolvedCall::Double0(from_wasmtime(func.typed(&self.store))?),
            ([F64], [F64]) => ResolvedCall::Double1(from_wasmtime(func.typed(&self.store))?),
            ([F64, F64], [F64]) => ResolvedCall::Double2(from_wasmtime(func.typed(&self.store))?),
            ([I32, I32], [I64]) => ResolvedCall::Bytes(from_wasmtime(func.typed(&self.store))?),
            _ => bail!("unsupported resolved export signature for {name:?}: {}", describe_func_type(&ty)),
        };
        let index = u32::try_from(self.resolved.len()).context("too many resolved exports")?;
        self.resolved.push(ResolvedFunc { name, call });
        Ok(self.function_id(index))
    }

    fn function_id(&self, index: u32) -> jlong {
        ((u64::from(self.generation) << 32) | u64::from(index)) as jlong
    }

    fn resolved_function(&self, id: jlong) -> Result<&ResolvedFunc> {
        if (id as u64 >> 32) as u32 != self.generation {
            bail!("stale resolved function: resolve the export again after hotReload()");
        }
        self.resolved
            .get(id as u32 as usize)
            .context("unknown resolved function slot")
    }

    /// Captures the fuel consumed by the guest call that just finished.
    fn record_consumed_fuel(&mut self) {
        if self.fuel_limit > 0 && let Ok(remaining) = self.store.get_fuel() {
            self.last_consumed_fuel = self.fuel_limit.saturating_sub(remaining);
        }
    }

    /// Resets the call's budget, deadline and (optionally) its cancellation flag.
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
            data.cancel_flag.store(false, Ordering::Relaxed);
        }
        data.deadline = timeout.map(|duration| Instant::now() + duration);
        data.interrupt_reason = None;
        // The epoch deadline callback re-arms the deadline every tick, so timeouts and
        // cancellation requests are honoured even though they are only evaluated while
        // the guest is running.
        self.store.set_epoch_deadline(1);
        if self.fuel_limit > 0 {
            from_wasmtime(self.store.set_fuel(self.fuel_limit))
                .context("failed to reset fuel for the next call")?;
        }
        Ok(())
    }

    /// Returns the module's exported linear memory named `memory`.
    fn memory(&mut self) -> Result<Memory> {
        self.memory.context("module does not export a linear memory named `memory`")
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, (a, b)));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, ()));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, ()));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, a));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, ()));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, a));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, ()));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, a));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, (a, b)));
        self.record_consumed_fuel();
        match result {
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
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, (a, b)));
        self.record_consumed_fuel();
        match result {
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
        let param_count = ty.params().len();
        if param_count != args.len() {
            let signature = describe_func_type(&ty);
            bail!(
                "export `{func_name}` has signature {signature}, but {} argument(s) were supplied",
                args.len()
            );
        }
        for (index, (expected, supplied)) in ty.params().zip(args.iter()).enumerate() {
            let supplied_type = from_wasmtime(supplied.ty(&self.store))
                .with_context(|| format!("failed to inspect argument {index}"))?;
            if !val_types_equal(&supplied_type, &expected) {
                let signature = describe_func_type(&ty);
                bail!(
                    "export `{func_name}` has signature {signature}, but argument {index} has type {supplied_type} (expected {expected})"
                );
            }
        }

        let mut results_buffer: Vec<Val> = Vec::with_capacity(ty.results().len());
        for result in ty.results() {
            results_buffer.push(default_val(&result).with_context(|| {
                let signature = describe_func_type(&ty);
                format!(
                    "export `{func_name}` ({signature}) uses a result type that is not supported by call(): `{result}` (only i32, i64, f32 and f64 are supported)"
                )
            })?);
        }

        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(func.call(&mut self.store, args, &mut results_buffer));
        self.record_consumed_fuel();
        match result {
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
    #[cfg(test)]
    fn call_bytes(&mut self, func_name: &str, input: &[u8]) -> Result<Vec<u8>> {
        Ok(self.invoke_bytes(FunctionTarget::Name(func_name), input.len(), |destination| {
            destination.copy_from_slice(input);
            Ok(())
        })?.to_vec())
    }

    #[cfg(test)]
    fn call_bytes_into(&mut self, func_name: &str, input: &[u8], output: &mut [u8]) -> Result<usize> {
        let bytes = self.invoke_bytes(FunctionTarget::Name(func_name), input.len(), |destination| {
            destination.copy_from_slice(input);
            Ok(())
        })?;
        output_region(bytes, output.len())?;
        output[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }

    /// Runs the byte ABI, transferring input into guest memory before execution and
    /// borrowing the validated output only after the guest has returned.
    fn invoke_bytes(
        &mut self,
        target: FunctionTarget<'_>,
        input_len: usize,
        copy_input: impl FnOnce(&mut [u8]) -> Result<()>,
    ) -> Result<&[u8]> {
        if let FunctionTarget::Id(id) = target {
            let entry = self.resolved_function(id)?;
            if !matches!(entry.call, ResolvedCall::Bytes(_)) {
                bail!("incompatible resolved byte call signature for {:?}", entry.name);
            }
        }
        let length = i32::try_from(input_len)
            .context("input buffer is too large for a WebAssembly i32 length")?;
        let memory = self.memory()?;
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        self.prepare_call(true)?;

        let input_ptr = if length == 0 {
            0
        } else {
            let alloc = self.allocator.as_ref().context(
                "module does not export `wasmcore_alloc(i32) -> i32`, which is required to pass non-empty input bytes",
            )?;
            let ptr = from_wasmtime(alloc.call(&mut self.store, length))
                .map_err(|error| self.classify_call_error("wasmcore_alloc", error))?;
            let start = ptr as u32 as usize;
            let end = start.checked_add(input_len).context("input buffer address overflow")?;
            let data = memory.data_mut(&mut self.store);
            let memory_len = data.len();
            let destination = data.get_mut(start..end).ok_or_else(|| {
                anyhow!(
                    "`wasmcore_alloc({length})` returned an out-of-bounds pointer {start} (linear memory is {memory_len} bytes)"
                )
            })?;
            copy_input(destination)?;

            // Arm the new deadline before checking the flag. An earlier cancellation
            // may already have bumped the epoch. A later one will hit the new deadline.
            self.prepare_call(false)?;
            if self.store.data().cancel_flag.load(Ordering::SeqCst) {
                let name = match target {
                    FunctionTarget::Name(name) => name,
                    FunctionTarget::Id(id) => &self.resolved[id as u32 as usize].name,
                };
                return Err(anyhow::Error::new(CallCancelled {
                    function: name.to_owned(),
                }));
            }
            ptr
        };

        let func = match target {
            FunctionTarget::Name(name) => from_wasmtime(
                self.instance.get_typed_func::<(i32, i32), i64>(&mut self.store, name),
            ).with_context(|| {
                format!("failed to resolve export `{name}` with signature (i32, i32) -> i64")
            })?,
            FunctionTarget::Id(id) => match &self.resolved[id as u32 as usize].call {
                ResolvedCall::Bytes(func) => func.clone(),
                _ => unreachable!("validated byte call signature"),
            },
        };
        let result = from_wasmtime(func.call(&mut self.store, (input_ptr, length)));
        self.record_consumed_fuel();
        let packed = result.map_err(|error| {
            let name = match target {
                FunctionTarget::Name(name) => name,
                FunctionTarget::Id(id) => &self.resolved[id as u32 as usize].name,
            };
            self.classify_call_error(name, error)
        })?;

        let (output_ptr, output_len) = unpack_buffer(packed);
        if output_len == 0 {
            return Ok(&[]);
        }
        let data = memory.data(&self.store);
        let end = output_ptr.checked_add(output_len).context("output buffer address overflow")?;
        data.get(output_ptr..end).ok_or_else(|| anyhow!(
            "module returned an out-of-bounds output buffer (ptr={output_ptr}, len={output_len}, linear memory is {} bytes)",
            data.len()
        ))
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
    fn read_memory(&mut self, offset: i32, length: i32) -> Result<&[u8]> {
        let memory = self.memory()?;
        read_memory_region(memory.data(&self.store), offset, length)
    }

    /// Returns the writable range beginning at the unsigned wasm pointer.
    fn write_memory(&mut self, offset: i32, length: usize) -> Result<&mut [u8]> {
        let memory = self.memory()?;
        write_memory_region(memory.data_mut(&mut self.store), offset, length)
    }

    /// Calls the guest's `wasmcore_alloc(size) -> ptr` allocator and returns its result.
    fn allocate(&mut self, size: i32) -> Result<i32> {
        if size < 0 {
            bail!("allocation size must not be negative, got {size}");
        }
        self.prepare_call(true)?;
        let alloc = self.allocator.as_ref().context(
            "module does not export `wasmcore_alloc(i32) -> i32`, which is required for `allocate`",
        )?;
        let _timed = TimedCallGuard::enter(self.timeout_ms > 0);
        let result = from_wasmtime(alloc.call(&mut self.store, size));
        self.record_consumed_fuel();
        match result {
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
                backtrace: format_wasm_backtrace(&error),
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

        // 5. Resource-limit failures (e.g. a trapping `memory.grow`) are plain errors.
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

/// Returns the engine for the requested `(fuel_limit > 0, debug_info)` mode.
/// Keeps debug-info engines isolated from release engines and AOT caches.
fn engine_for(fuel_limit: u64, debug_info: bool) -> Result<&'static Engine> {
    let metered = fuel_limit > 0;
    let singleton = &ENGINES[usize::from(metered)][usize::from(debug_info)];
    singleton
        .get_or_init(|| {
            let mut config = Config::new();
            config
                .consume_fuel(metered)
                .epoch_interruption(true)
                .cranelift_opt_level(OptLevel::Speed)
                .wasm_simd(true)
                .wasm_bulk_memory(true)
                .wasm_multi_value(true)
                .parallel_compilation(true)
                .debug_info(debug_info)
                .wasm_backtrace_max_frames(std::num::NonZeroUsize::new(MAX_BACKTRACE_FRAMES))
                .wasm_backtrace_details(if debug_info {
                    wasmtime::WasmBacktraceDetails::Enable
                } else {
                    wasmtime::WasmBacktraceDetails::Disable
                });
            let engine = Engine::new(&config).map_err(|error| format!("{error:#}"))?;
            EPOCH_TICKER
                .get_or_init(|| {
                    // Initialize the condvar pair before spawning the worker.
                    let _ = ticker_notify();
                    std::thread::Builder::new()
                        .name("wasmcore-epoch".to_owned())
                        .spawn(|| loop {
                            let (lock, cvar) = ticker_notify();
                            {
                                let mut pending =
                                    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                                while ACTIVE_TIMED_CALLS.load(Ordering::Acquire) == 0 && !*pending {
                                    pending = cvar
                                        .wait(pending)
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                }
                                *pending = false;
                            }
                            while ACTIVE_TIMED_CALLS.load(Ordering::Acquire) > 0 {
                                std::thread::sleep(EPOCH_TICK);
                                bump_all_epochs();
                            }
                        })
                        .map(|_| ())
                        .map_err(|error| format!("failed to start epoch ticker: {error}"))
                })
                .as_ref()
                .map_err(Clone::clone)?;
            Ok(engine)
        })
        .as_ref()
        .map_err(|error| load_failure(format!("failed to initialize Wasmtime: {error}")))
}

#[cfg(test)]
fn engine() -> Result<&'static Engine> {
    engine_for(DEFAULT_FUEL_PER_CALL, false)
}

/// Resolves JNI metadata in the class loader that loaded the library.
///
/// # Safety
/// The JVM must supply its live invocation interface.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn JNI_OnLoad(
    vm: *mut jni::sys::JavaVM,
    _reserved: *mut std::ffi::c_void,
) -> jint {
    let initialized = catch_unwind(AssertUnwindSafe(|| -> jni::errors::Result<()> {
        // SAFETY: the JVM provides its live invocation interface to JNI_OnLoad.
        let vm = unsafe { JavaVM::from_raw(vm) };
        let metadata = vm.with_local_frame(16, Metadata::new)?;
        let _ = JNI.set(metadata);
        Ok(())
    }));
    match initialized {
        Ok(Ok(())) => jni::sys::JNI_VERSION_1_8,
        Ok(Err(error)) => {
            eprintln!("[wasmcore] failed to initialize JNI metadata: {error}");
            jni::sys::JNI_ERR
        }
        Err(_) => jni::sys::JNI_ERR,
    }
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
            HostFunctionKind::Dynamic => {
                let context = spec.context.clone().ok_or_else(|| {
                    load_failure(format!(
                        "dynamic host function `{qualified_name}` is missing its WasmHostContext object"
                    ))
                })?;
                let expected_results = spec.result_types.clone();
                let func_type = FuncType::new(
                    engine,
                    spec.param_types.iter().cloned(),
                    spec.result_types.iter().cloned(),
                );
                linker.func_new(
                    &spec.module,
                    &spec.name,
                    func_type,
                    move |mut caller: Caller<'_, StoreData>,
                          params: &[Val],
                          results: &mut [Val]|
                          -> wasmtime::Result<()> {
                        // Install this caller's view or clear any enclosing caller's view.
                        let _guard = caller
                            .get_export("memory")
                            .and_then(|export| export.into_memory())
                            .map(|memory| {
                                let data = memory.data_mut(&mut caller);
                                HostMemoryGuard::enter(data.as_mut_ptr(), data.len())
                            })
                            .unwrap_or_else(HostMemoryGuard::clear);
                        invoke_java_dynamic(
                            &context,
                            &callback,
                            &name,
                            params,
                            &expected_results,
                            results,
                        )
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
    call: impl FnOnce(&mut Env) -> jni::errors::Result<T>,
) -> wasmtime::Result<T> {
    let failed = |message: String| {
        wasmtime::Error::new(HostFailure {
            host_function: qualified_name.to_owned(),
            message,
        })
    };
    let result = JavaVM::singleton().and_then(|vm| {
        // JNI calls originate on attached Java threads. Primitive callbacks create no
        // local references on success; dynamic callbacks use a separate local frame.
        vm.with_top_local_frame(|env| match call(env) {
            Err(_) if env.exception_check() => {
                let description = take_pending_exception(env);
                Ok(Err(failed(format!("host function `{qualified_name}` threw {description}"))))
            }
            result => Ok(result.map_err(|error| {
                failed(format!("host function `{qualified_name}` failed: {error}"))
            })),
        })
    });
    result.map_err(|error| {
        failed(format!("host function `{qualified_name}` could not access the JVM: {error}"))
    })?
}

/// Calls `WasmHostFunction.invoke(int, int)`.
fn invoke_java_i32_to_i32(
    callback: &GlobalObject,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<i32> {
    call_java(qualified_name, |env| {
        // SAFETY: registration validates the callback interface and these arguments match it.
        unsafe { metadata().host(HostFunctionKind::Int2Int).call(env, callback.as_obj(), [JValue::Int(a), JValue::Int(b)]) }?
        .i()
    })
}

/// Calls `WasmHostFunctionLong.invoke(long, long)`.
fn invoke_java_i64_to_i64(
    callback: &GlobalObject,
    qualified_name: &str,
    a: i64,
    b: i64,
) -> wasmtime::Result<i64> {
    call_java(qualified_name, |env| {
        // SAFETY: registration validates the callback interface and these arguments match it.
        unsafe { metadata().host(HostFunctionKind::Long2Long).call(env, callback.as_obj(), [JValue::Long(a), JValue::Long(b)]) }?
        .j()
    })
}

/// Calls `WasmHostFunctionDouble.invoke(double, double)`.
fn invoke_java_f64_to_f64(
    callback: &GlobalObject,
    qualified_name: &str,
    a: f64,
    b: f64,
) -> wasmtime::Result<f64> {
    call_java(qualified_name, |env| {
        // SAFETY: registration validates the callback interface and these arguments match it.
        unsafe { metadata().host(HostFunctionKind::Double2Double).call(env, callback.as_obj(), [JValue::Double(a), JValue::Double(b)]) }?
        .d()
    })
}

/// Calls `WasmHostFunctionVoid.invoke(int, int)`.
fn invoke_java_i32_to_void(
    callback: &GlobalObject,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<()> {
    call_java(qualified_name, |env| {
        // SAFETY: registration validates the callback interface and these arguments match it.
        unsafe { metadata().host(HostFunctionKind::Int2Void).call(env, callback.as_obj(), [JValue::Int(a), JValue::Int(b)]) }?;
        Ok(())
    })
}

/// Calls `WasmDynamicHostFunction.call(WasmHostContext, Object[]) -> Object[]`.
fn invoke_java_dynamic(
    context: &GlobalObject,
    callback: &GlobalObject,
    qualified_name: &str,
    params: &[Val],
    expected_results: &[ValType],
    results: &mut [Val],
) -> wasmtime::Result<()> {
    call_java(qualified_name, |env| {
        env.with_local_frame(16, |env| {
            let boxed_args = box_java_results(env, params)?;
            // SAFETY: registration checked the callback interface and both objects match the signature.
            let returned = unsafe {
                metadata().host(HostFunctionKind::Dynamic).call(env, callback.as_obj(), [
                    JValue::Object(context.as_obj()),
                    JValue::Object(&boxed_args),
                ])
            }?.l()?;
            let invalid = |env: &mut Env, message: String| -> jni::errors::Result<()> {
                throw_message(env, "java/lang/IllegalStateException", &message)?;
                Err(jni::errors::Error::JavaException)
            };
            if returned.is_null() {
                return if expected_results.is_empty() {
                    Ok(())
                } else {
                    invalid(env, format!(
                        "dynamic host function `{qualified_name}` returned null, expected {} value(s)", expected_results.len()
                    ))
                };
            }
            // SAFETY: the cached callback method returns Object[].
            let array = unsafe { JObjectArray::<JObject>::from_raw(env, returned.into_raw()) };
            let length = array.len(env)?;
            if length != expected_results.len() {
                return invalid(env, format!(
                    "dynamic host function `{qualified_name}` returned {length} values, expected {}", expected_results.len()
                ));
            }
            let types = metadata();
            for (index, (expected, result)) in expected_results.iter().zip(results.iter_mut()).enumerate() {
                let element = array.get_element(env, index)?;
                if element.is_null() {
                    return invalid(env, format!(
                        "dynamic host function `{qualified_name}` returned null at result index {index}"
                    ));
                }
                let (number, name) = match expected {
                    ValType::I32 => (&types.integer, "Integer"),
                    ValType::I64 => (&types.long, "Long"),
                    ValType::F32 => (&types.float, "Float"),
                    ValType::F64 => (&types.double, "Double"),
                    other => return invalid(env, format!("unsupported result type `{other}`")),
                };
                if !env.is_instance_of(&element, number.unbox.class())? {
                    return invalid(env, format!(
                        "dynamic host function `{qualified_name}` expected {name} at result index {index}"
                    ));
                }
                // SAFETY: the wrapper class was checked and the accessor takes no arguments.
                *result = unsafe { unbox_number(env, &element, number) }?;
            }
            Ok(())
        })
    })
}

/// Calls `WasmHostFunctionWithMemory.invoke(WasmHostContext, int, int)`.
fn invoke_java_with_memory(
    context: &GlobalObject,
    callback: &GlobalObject,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<i32> {
    call_java(qualified_name, |env| {
        let context_object = context.as_obj();
        // SAFETY: registration validates the callback interface and these arguments match it.
        unsafe { metadata().host(HostFunctionKind::Int2IntWithMemory).call(env, callback.as_obj(), [JValue::Object(context_object), JValue::Int(a), JValue::Int(b)]) }?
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
fn take_pending_exception(env: &mut Env) -> String {
    let Some(throwable) = env.exception_occurred() else {
        return "a Java exception (no description)".to_owned();
    };
    env.exception_clear();
    let throwable = throwable.auto();

    // SAFETY: ExceptionOccurred returns a Throwable and toString takes no arguments.
    let formatted = unsafe { metadata().throwable_string.call(env, throwable.as_ref(), []) }
        .ok()
        .and_then(|value| value.l().ok())
        .and_then(|object| {
            // SAFETY: Throwable.toString returns String.
            let string = unsafe { JString::from_raw(env, object.into_raw()) }.auto();
            string.try_to_string(env).ok()
        });
    if env.exception_check() {
        env.exception_clear();
    }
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
fn compile_module(
    engine: &Engine,
    wasm_bytes: &[u8],
    max_module_bytes: usize,
    cache_dir: Option<&Path>,
) -> Result<Module> {
    compile_with_optional_cache(engine, wasm_bytes, max_module_bytes, cache_dir)
}

/// Creates a fresh store and instantiates `module` in it.
///
/// The module's `start` function (if any) runs during instantiation and is covered by
/// the initial fuel budget, memory limit and timeout. This runs without holding
/// any loaded instance's lock.
fn instantiate_module(
    engine: &Engine,
    module: &Module,
    fuel_limit: u64,
    timeout_ms: u64,
    memory_limit_bytes: usize,
    host_functions: &[HostFunctionSpec],
    wasi_config: Option<&WasiConfig>,
    cancel_flag: Arc<AtomicBool>,
    debug_info: bool,
) -> Result<WasmInstance> {
    if !Engine::same(engine, module.engine()) || !Engine::same(engine, engine_for(fuel_limit, debug_info)?) {
        return Err(load_failure("compiled module engine does not match the requested fuel/debug mode"));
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
        if data.cancel_flag.load(Ordering::Acquire) {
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
    if fuel_limit > 0 {
        from_wasmtime(store.set_fuel(fuel_limit))
            .map_err(|error| load_failure(format!("failed to set the initial fuel budget: {error:#}")))?;
    }
    store.data_mut().deadline = if timeout_ms == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(timeout_ms))
    };
    store.set_epoch_deadline(1);

    let custom_linker;
    let linker = if wasi_config.is_some() && host_functions.is_empty() {
        // WASI functions read configuration and callbacks from each store. Share only
        // linkers without Java host functions, whose closures capture callback references.
        static WASI_LINKERS: [[OnceLock<Result<Linker<StoreData>, String>>; 2]; 2] =
            [const { [const { OnceLock::new() }; 2] }; 2];
        WASI_LINKERS[usize::from(fuel_limit > 0)][usize::from(debug_info)]
            .get_or_init(|| build_linker(engine, &[], true).map_err(|error| format!("{error:#}")))
            .as_ref()
            .map_err(|error| anyhow!("{error}"))?
    } else {
        custom_linker = build_linker(engine, host_functions, wasi_config.is_some())?;
        &custom_linker
    };
    let _timed = TimedCallGuard::enter(timeout_ms > 0);
    let instance = from_wasmtime(linker.instantiate(&mut store, module)).map_err(|error| {
        let mut message = format!("failed to instantiate WebAssembly module: {error:#}");
        if wasi_config.is_none() && message.contains("wasi_snapshot_preview1") {
            message.push_str(
                " (hint: this module imports WASI Preview 1 functions; enable WASI with WasmModuleOptions.withWasi(WasiOptions.defaults()))",
            );
        }
        load_failure(message)
    })?;

    let memory = instance.get_memory(&mut store, "memory");
    let allocator = instance.get_typed_func::<i32, i32>(&mut store, "wasmcore_alloc").ok();
    let (exports, imports) = describe_module(module);
    Ok(WasmInstance {
        store,
        instance,
        generation: 0,
        resolved: Vec::new(),
        memory,
        allocator,
        fuel_limit,
        last_consumed_fuel: 0,
        timeout_ms,
        exports,
        imports,
    })
}

// ---------------------------------------------------------------------------
// Sharded handle tables (handle -> Arc<InstanceSlot> / Arc<CompiledEntry>)
// ---------------------------------------------------------------------------

fn instances() -> &'static ShardedMap<InstanceSlot> {
    INSTANCES.get_or_init(ShardedMap::new)
}

fn lock_instance(slot: &Mutex<WasmInstance>) -> MutexGuard<'_, WasmInstance> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Looks up the slot for `handle`, holding the shard read lock only for the clone.
fn lookup_slot(handle: i64) -> Result<Arc<InstanceSlot>> {
    instances()
        .get_cloned(handle)
        .ok_or_else(|| anyhow!("unknown or already unloaded module handle: {handle}"))
}

/// Runs `body` against the instance behind `handle`.
///
/// The shard read lock is released before the instance mutex is taken, so a long call
/// on one module never delays `load`, `unload` or calls on other modules. Calls on the
/// same module are still serialized by the instance mutex.
fn with_instance<T>(handle: i64, body: impl FnOnce(&mut WasmInstance) -> Result<T>) -> Result<T> {
    let slot = lookup_slot(handle)?;
    let mut instance = lock_instance(&slot.instance);
    body(&mut instance)
}

/// Inserts a freshly instantiated module into the sharded handle table.
fn store_instance(instance: WasmInstance, cancel_flag: Arc<AtomicBool>, debug_info: bool) -> i64 {
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let slot = Arc::new(InstanceSlot {
        metered: instance.fuel_limit > 0,
        debug_info,
        instance: Mutex::new(instance),
        cancel_flag,
    });
    instances().insert(handle, slot);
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
    cache_dir: Option<&Path>,
    debug_info: bool,
) -> Result<i64> {
    let engine = engine_for(fuel_limit, debug_info)?;
    let module = compile_module(engine, wasm_bytes, max_module_bytes, cache_dir)?;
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
        debug_info,
    )?;
    Ok(store_instance(instance, cancel_flag, debug_info))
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
    cache_dir: Option<&Path>,
    debug_info: bool,
) -> Result<bool> {
    if handle == INVALID_HANDLE {
        bail!("invalid module handle: {handle}");
    }

    // Cheap existence check first so we do not compile for a handle that is gone.
    let Some(slot) = instances().get_cloned(handle) else {
        return Ok(false);
    };

    if slot.metered != (fuel_limit > 0) {
        return Err(load_failure("hot reload must preserve the module's fuel mode"));
    }
    if slot.debug_info != debug_info {
        return Err(load_failure("hot reload must preserve the module's debug mode"));
    }

    // Compile and instantiate outside every lock: the old instance keeps serving calls
    // meanwhile. The replacement shares the slot's cancellation flag so `cancel(handle)`
    // keeps working across the swap.
    let engine = engine_for(fuel_limit, debug_info)?;
    let module = compile_module(engine, wasm_bytes, max_module_bytes, cache_dir)?;
    let mut replacement = instantiate_module(
        engine,
        &module,
        fuel_limit,
        timeout_ms,
        memory_limit_bytes,
        host_functions,
        wasi_config,
        slot.cancel_flag.clone(),
        debug_info,
    )?;

    // Wait for any in-flight call on this module to finish (no shard lock is held while
    // waiting, so calls on other modules and nested host calls are never blocked).
    let mut instance = lock_instance(&slot.instance);

    // While holding the instance lock, take only this handle's shard read lock to make
    // the final "still the same slot?" check and swap atomic with respect to `unload`.
    let shard = instances().read_shard(handle);
    let still_loaded = shard
        .get(&handle)
        .is_some_and(|current| Arc::ptr_eq(current, &slot));
    if !still_loaded {
        // Unloaded (or replaced) while the replacement was compiling; drop it outside locks.
        drop(shard);
        drop(instance);
        drop(replacement);
        return Ok(false);
    }
    replacement.generation = instance.generation.checked_add(1)
        .context("module reload generation exhausted")?;
    let previous = std::mem::replace(&mut *instance, replacement);
    drop(shard);
    drop(instance);
    drop(previous);
    Ok(true)
}

/// Removes `handle` from its shard table, signals cancellation for any active call,
/// and drops the instance outside every lock.
///
/// Unloading an unknown or already-unloaded handle is a harmless no-op.
fn unload_impl(handle: i64) {
    let removed = instances().remove(handle);
    if let Some(slot) = removed {
        slot.cancel_flag.store(true, Ordering::Release);
        bump_engine_epoch(slot.metered, slot.debug_info);
        drop(slot);
    }
}

/// Requests lock-free cancellation of the call currently running on `handle` (if any).
///
/// Never acquires the instance mutex: sets the atomic cancellation flag and immediately
/// increments the engine epoch so even untimed calls abort promptly while the ticker
/// thread stays parked. Returns `false` if the handle is not loaded.
fn cancel_impl(handle: i64) -> bool {
    match instances().get_cloned(handle) {
        Some(slot) => {
            slot.cancel_flag.store(true, Ordering::SeqCst);
            bump_engine_epoch(slot.metered, slot.debug_info);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Compiled modules (compile once, instantiate many times)
// ---------------------------------------------------------------------------

fn compiled_modules() -> &'static ShardedMap<CompiledEntry> {
    COMPILED_MODULES.get_or_init(ShardedMap::new)
}

struct CompiledEntry {
    initial: Module,
    // Alternate engine variants compiled lazily on demand: [metered][debug_info].
    variants: [[Mutex<Option<Module>>; 2]; 2],
    wasm_bytes: Box<[u8]>,
    cache_dir: Option<std::path::PathBuf>,
}

/// Compiles the requested artifact and stores it under a fresh handle.
fn compile_impl(
    wasm_bytes: &[u8],
    max_module_bytes: usize,
    cache_dir: Option<&Path>,
    fuel_limit: u64,
    debug_info: bool,
) -> Result<i64> {
    let initial = compile_module(
        engine_for(fuel_limit, debug_info)?, wasm_bytes, max_module_bytes, cache_dir,
    )?;
    let compiled = CompiledEntry {
        initial,
        variants: [
            [Mutex::new(None), Mutex::new(None)],
            [Mutex::new(None), Mutex::new(None)],
        ],
        wasm_bytes: wasm_bytes.into(),
        cache_dir: cache_dir.map(Path::to_path_buf),
    };
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    compiled_modules().insert(handle, Arc::new(compiled));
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
    debug_info: bool,
) -> Result<i64> {
    let compiled = compiled_modules()
        .get_cloned(compiled_handle)
        .ok_or_else(|| {
            anyhow!("unknown or already released compiled module handle: {compiled_handle}")
        })?;
    let metered = fuel_limit > 0;
    let engine = engine_for(fuel_limit, debug_info)?;
    let module = if Engine::same(engine, compiled.initial.engine()) {
        compiled.initial.clone()
    } else {
        let mut slot = compiled.variants[usize::from(metered)][usize::from(debug_info)]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(module) = slot.as_ref() {
            module.clone()
        } else {
            let module = compile_module(
                engine,
                &compiled.wasm_bytes,
                compiled.wasm_bytes.len(),
                compiled.cache_dir.as_deref(),
            )?;
            *slot = Some(module.clone());
            module
        }
    };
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
        debug_info,
    )?;
    Ok(store_instance(instance, cancel_flag, debug_info))
}

/// Releases a compiled-module handle. Instances already created from it keep working.
fn release_compiled_impl(compiled_handle: i64) {
    let removed = compiled_modules().remove(compiled_handle);
    drop(removed);
}

// ---------------------------------------------------------------------------
// Instance operation wrappers
// ---------------------------------------------------------------------------

fn call_void_impl(handle: i64, func_name: &str) -> Result<()> {
    with_instance(handle, |instance| instance.call_void(func_name))
}

fn last_consumed_fuel_impl(handle: i64) -> Result<u64> {
    with_instance(handle, |instance| Ok(instance.last_consumed_fuel))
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

#[cfg(test)]
fn call_bytes_impl(handle: i64, func_name: &str, input: &[u8]) -> Result<Vec<u8>> {
    with_instance(handle, |instance| instance.call_bytes(func_name, input))
}

fn has_export_impl(handle: i64, name: &str) -> Result<bool> {
    with_instance(handle, |instance| Ok(instance.has_export(name)))
}

#[cfg(test)]
fn read_memory_impl(handle: i64, offset: i32, length: i32) -> Result<Vec<u8>> {
    with_instance(handle, |instance| Ok(instance.read_memory(offset, length)?.to_vec()))
}

#[cfg(test)]
fn write_memory_impl(handle: i64, offset: i32, data: &[u8]) -> Result<()> {
    with_instance(handle, |instance| {
        instance.write_memory(offset, data.len())?.copy_from_slice(data);
        Ok(())
    })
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
fn throw_new_object<const N: usize>(
    env: &mut Env,
    class_name: &str,
    args: [JValue<'_>; N],
) -> Result<()> {
    // SAFETY: exception helpers supply arguments matching each cached constructor.
    let object = unsafe { metadata().exception(class_name).construct(env, args) }?;
    Ok(throw_java_exception(env, object)?)
}

fn throw_message(env: &mut Env, class_name: &str, message: &str) -> jni::errors::Result<()> {
    let message = env.new_string(message)?;
    // SAFETY: the callers select an exception with a cached (String) constructor.
    let object = unsafe { metadata().exception(class_name).construct(env, [JValue::Object(&message)]) }?;
    throw_java_exception(env, object)
}

fn throw_java_exception(env: &mut Env, object: JObject) -> jni::errors::Result<()> {
    // SAFETY: the object was constructed from a cached exception class.
    let exception = unsafe { JThrowable::from_raw(env, object.into_raw()) };
    match env.throw(exception) {
        Err(jni::errors::Error::JavaException) => Ok(()),
        result => result,
    }
}

fn throw_with_one_string(env: &mut Env, class_name: &str, message: &str) -> Result<()> {
    Ok(throw_message(env, class_name, message)?)
}

fn throw_with_two_strings(
    env: &mut Env,
    class_name: &str,
    first: &str,
    second: &str,
) -> Result<()> {
    let first_string = env.new_string(first)?;
    let second_string = env.new_string(second)?;
    throw_new_object(
        env,
        class_name,

        [JValue::Object(&first_string), JValue::Object(&second_string)],
    )
}

fn throw_with_three_strings(
    env: &mut Env,
    class_name: &str,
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

        [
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
    env: &mut Env,
    class_name: &str,
    message: &str,
    function: &str,
    value: jint,
) -> Result<()> {
    let message_string = env.new_string(message)?;
    let function_string = env.new_string(function)?;
    throw_new_object(
        env,
        class_name,

        [
            JValue::Object(&message_string),
            JValue::Object(&function_string),
            JValue::Int(value),
        ],
    )
}

fn throw_with_strings_and_long(
    env: &mut Env,
    class_name: &str,
    message: &str,
    function: &str,
    value: jlong,
) -> Result<()> {
    let message_string = env.new_string(message)?;
    let function_string = env.new_string(function)?;
    throw_new_object(
        env,
        class_name,

        [
            JValue::Object(&message_string),
            JValue::Object(&function_string),
            JValue::Long(value),
        ],
    )
}

/// Throws the most specific Java exception for `error`.
///
/// Falls back to `WasmExecutionException(message)` if a typed exception cannot be constructed.
fn throw_failure(env: &mut Env, error: &anyhow::Error) {
    if env.exception_check() {
        env.exception_clear();
    }
    let message = format!("{error:#}");

    let thrown = if let Some(fuel) = error.downcast_ref::<FuelExhausted>() {
        throw_with_strings_and_long(
            env,
            FUEL_EXCEPTION_CLASS,
            &message,
            &fuel.function,
            jlong::try_from(fuel.limit).unwrap_or(jlong::MAX),
        )
    } else if let Some(timeout) = error.downcast_ref::<CallTimeout>() {
        throw_with_strings_and_long(
            env,
            TIMEOUT_EXCEPTION_CLASS,
            &message,
            &timeout.function,
            jlong::try_from(timeout.timeout_ms).unwrap_or(jlong::MAX),
        )
    } else if let Some(cancelled) = error.downcast_ref::<CallCancelled>() {
        throw_with_two_strings(
            env,
            CANCELLED_EXCEPTION_CLASS,
            &message,
            &cancelled.function,
        )
    } else if let Some(exit) = error.downcast_ref::<GuestExit>() {
        throw_with_strings_and_int(
            env,
            EXIT_EXCEPTION_CLASS,
            &message,
            &exit.function,
            exit.code,
        )
    } else if let Some(host) = error.downcast_ref::<HostCallFailed>() {
        throw_with_three_strings(
            env,
            HOST_EXCEPTION_CLASS,
            &message,
            &host.function,
            &host.host_function,
        )
    } else if let Some(trap) = error.downcast_ref::<GuestTrap>() {
        throw_with_three_strings(
            env,
            TRAP_EXCEPTION_CLASS,
            &message,
            &trap.function,
            trap.kind,
        )
    } else if let Some(limit) = error.downcast_ref::<GuestMemoryLimit>() {
        throw_with_three_strings(
            env,
            TRAP_EXCEPTION_CLASS,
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
        if env.exception_check() {
            env.exception_clear();
        }
        eprintln!("[wasmcore] failed to construct a typed exception; falling back: {message}");
        if let Err(error) = throw_with_one_string(env, EXCEPTION_CLASS, &message) {
            eprintln!("[wasmcore] failed to throw {EXCEPTION_CLASS}: {error}");
            if !env.exception_check() {
                let _ = throw_message(env, "java/lang/RuntimeException", &message);
            }
        }
    }
}

/// Throws `dev.wasmcore.WasmExecutionException` for native-level failures (panics).
fn throw_wasm_exception(env: &mut Env, message: &str) {
    if env.exception_check() {
        env.exception_clear();
    }
    if let Err(error) = throw_with_one_string(env, EXCEPTION_CLASS, message) {
        eprintln!(
            "[wasmcore] failed to throw {EXCEPTION_CLASS}: {error}; original message: {message}"
        );
        if !env.exception_check() {
            let _ = throw_message(env, "java/lang/RuntimeException", message);
        }
    }
}

/// Guards a native method body: converts errors into typed Java exceptions and panics
/// into `WasmExecutionException`, returning `on_error` instead of ever unwinding into
/// the JVM.
fn jni_guard<'local, T: Default, F>(env: &mut EnvUnowned<'local>, on_error: T, body: F) -> T
where
    F: FnOnce(&mut Env<'local>) -> Result<T>,
{
    env.with_env(|env| -> jni::errors::Result<T> {
        let value = match catch_unwind(AssertUnwindSafe(|| body(env))) {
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
        };
        Ok(value)
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

// ---------------------------------------------------------------------------
// JNI argument helpers
// ---------------------------------------------------------------------------

fn read_bytes(env: &mut Env, array: &JByteArray) -> Result<Vec<u8>> {
    let mut bytes = vec![0; java_array_length(env, array)?];
    copy_from_java_array(env, array, &mut bytes)?;
    Ok(bytes)
}

fn read_string(env: &mut Env, value: &JString) -> Result<String> {
    if value.is_null() {
        bail!("string argument must not be null");
    }
    value.try_to_string(env).context("failed to copy string from the JVM")
}

fn parse_fuel_limit(fuel_limit: jlong) -> u64 {
    fuel_limit.max(0) as u64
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
    env: &mut Env,
    array: &JObjectArray<JString>,
    index: usize,
    array_name: &str,
) -> Result<String> {
    let string = array.get_element(env, index)
        .with_context(|| format!("failed to read {array_name}[{index}]"))?
        .auto();
    if string.is_null() {
        bail!("{array_name}[{index}] must not be null");
    }
    string.try_to_string(env)
        .with_context(|| format!("failed to copy {array_name}[{index}] from the JVM"))
}

/// Reads the parallel `hostModules` / `hostNames` / `hostCallbacks` arrays into specs.
///
/// Each callback is pinned with a JNI global reference so it stays reachable for as long
/// as the linker closure (and therefore the module instance) can invoke it.
fn read_host_functions(
    env: &mut Env,
    modules: &JObjectArray<JString>,
    names: &JObjectArray<JString>,
    kinds: &JIntArray,
    callbacks: &JObjectArray,
    param_sigs: &JObjectArray<JString>,
    result_sigs: &JObjectArray<JString>,
) -> Result<Vec<HostFunctionSpec>> {
    if modules.is_null()
        || names.is_null()
        || kinds.is_null()
        || callbacks.is_null()
        || param_sigs.is_null()
        || result_sigs.is_null()
    {
        bail!(
            "hostModules, hostNames, hostKinds, hostCallbacks, hostParamSigs and hostResultSigs must not be null (pass empty arrays when there are no host functions)"
        );
    }
    let module_count = modules.len(env)
        .context("failed to read the hostModules length")? as usize;
    let name_count = names.len(env)
        .context("failed to read the hostNames length")? as usize;
    let kind_count = kinds.len(env)
        .context("failed to read the hostKinds length")? as usize;
    let callback_count = callbacks.len(env)
        .context("failed to read the hostCallbacks length")? as usize;
    let param_sig_count = param_sigs.len(env)
        .context("failed to read the hostParamSigs length")? as usize;
    let result_sig_count = result_sigs.len(env)
        .context("failed to read the hostResultSigs length")? as usize;
    if module_count != name_count
        || name_count != kind_count
        || kind_count != callback_count
        || callback_count != param_sig_count
        || param_sig_count != result_sig_count
    {
        bail!(
            "host binding arrays must have the same length (got {module_count}, {name_count}, {kind_count}, {callback_count}, {param_sig_count}, {result_sig_count})"
        );
    }
    let mut kind_codes = vec![0 as jint; kind_count];
    if kind_count > 0 {
        kinds.get_region(env, 0, &mut kind_codes)
            .context("failed to read hostKinds")?;
    }

    let mut specs = Vec::with_capacity(module_count);
    for index in 0..module_count {
        let module = read_string_element(env, modules, index, "hostModules")?;
        let name = read_string_element(env, names, index, "hostNames")?;
        let kind = HostFunctionKind::from_wire(kind_codes[index])?;
        let callback = callbacks.get_element(env, index)
            .with_context(|| format!("failed to read hostCallbacks[{index}]"))?
            .auto();
        if callback.is_null() {
            bail!("hostCallbacks[{index}] must not be null");
        }
        if !env.is_instance_of(&callback, metadata().host(kind).class())? {
            bail!("hostCallbacks[{index}] does not implement the required host callback interface");
        }
        let callback = env
            .new_global_ref(&*callback)
            .with_context(|| {
                format!("failed to create a global reference for host function `{module}.{name}`")
            })?;
        let needs_context =
            kind == HostFunctionKind::Int2IntWithMemory || kind == HostFunctionKind::Dynamic;
        let context = if needs_context {
            // SAFETY: WasmHostContext has a cached no-argument constructor.
            let context_object = unsafe { metadata().host_context.construct(env, []) }
                .with_context(|| {
                    format!("failed to create a WasmHostContext for host function `{module}.{name}`")
                })?
                .auto();
            Some(env.new_global_ref(&*context_object).with_context(|| {
                format!("failed to pin the WasmHostContext for host function `{module}.{name}`")
            })?)
        } else {
            None
        };
        let (param_types, result_types) = if kind == HostFunctionKind::Dynamic {
            let p_sig = read_string_element(env, param_sigs, index, "hostParamSigs")?;
            let r_sig = read_string_element(env, result_sigs, index, "hostResultSigs")?;
            (
                decode_val_types(&p_sig, MAX_DYNAMIC_PARAMS, "hostParamSigs")?,
                decode_val_types(&r_sig, MAX_DYNAMIC_RESULTS, "hostResultSigs")?,
            )
        } else {
            (Vec::new(), Vec::new())
        };
        specs.push(HostFunctionSpec {
            module,
            name,
            kind,
            callback: Arc::new(callback),
            context: context.map(Arc::new),
            param_types,
            result_types,
        });
    }
    Ok(specs)
}

fn direct_buffer_capacity(env: &Env, buffer: &JByteBuffer, label: &str) -> Result<usize> {
    if buffer.is_null() {
        bail!("{label} ByteBuffer must not be null");
    }
    env.get_direct_buffer_capacity(buffer).map_err(|_| {
        anyhow!("{label} ByteBuffer must be a direct buffer (allocate one with ByteBuffer.allocateDirect)")
    })
}

fn direct_buffer_address(env: &Env, buffer: &JByteBuffer, label: &str) -> Result<usize> {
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
fn output_region(bytes: &[u8], capacity: usize) -> Result<()> {
    if bytes.len() > capacity {
        bail!(
            "output buffer is too small: module returned {} bytes but the destination buffer has room for {capacity}",
            bytes.len()
        );
    }
    Ok(())
}

fn java_array_length(env: &Env, array: &JByteArray) -> Result<usize> {
    if array.is_null() {
        bail!("byte array argument must not be null");
    }
    Ok(array.len(env)? as usize)
}

// JNI byte and Rust u8 have identical size, alignment and valid bit patterns.
fn copy_from_java_array(env: &Env, input: &JByteArray, destination: &mut [u8]) -> Result<()> {
    if destination.is_empty() {
        return Ok(());
    }
    let signed = unsafe {
        std::slice::from_raw_parts_mut(destination.as_mut_ptr().cast(), destination.len())
    };
    input.get_region(env, 0, signed)
        .context("failed to copy byte array from the JVM")
}

fn copy_to_java_array(env: &mut Env, bytes: &[u8]) -> Result<jbyteArray> {
    let array = JByteArray::new(env, bytes.len()).context("failed to allocate output byte array")?;
    if !bytes.is_empty() {
        let signed = unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast(), bytes.len()) };
        array.set_region(env, 0, signed)?;
    }
    Ok(array.into_raw())
}

fn call_bytes_array(
    env: &mut Env,
    handle: jlong,
    target: FunctionTarget<'_>,
    input: &JByteArray,
) -> Result<jbyteArray> {
    let length = java_array_length(env, input)?;
    with_instance(handle, |instance| {
        let output = instance.invoke_bytes(target, length, |destination| {
            copy_from_java_array(env, input, destination)
        })?;
        copy_to_java_array(env, output)
    })
}

#[allow(clippy::too_many_arguments)]
fn call_bytes_direct_impl(
    env: &mut Env,
    handle: i64,
    target: FunctionTarget<'_>,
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
    // zero-capacity direct buffers (whose address may be null) working without
    // forming a dangling non-null pointer from a non-zero offset.
    let input_start = if input_length == 0 {
        0
    } else {
        direct_buffer_address(env, input_buffer, "input")?
            .checked_add(input_offset)
            .context("input buffer address overflow")?
    };
    let output_start = if output_length == 0 {
        0
    } else {
        direct_buffer_address(env, output_buffer, "output")?
            .checked_add(output_offset)
            .context("output buffer address overflow")?
    };

    with_instance(handle, |instance| {
        let output = instance.invoke_bytes(target, input_length, |destination| {
            if !destination.is_empty() {
                // The direct buffer is live for the JNI call. Read input before writing
                // output so overlapping Java buffers need no staging allocation or aliases.
                unsafe {
                    std::ptr::copy(input_start as *const u8, destination.as_mut_ptr(), destination.len());
                }
            }
            Ok(())
        })?;
        output_region(output, output_length)?;
        if !output.is_empty() {
            // The validated output region is live and writable for this JNI call.
            unsafe {
                std::ptr::copy(output.as_ptr(), output_start as *mut u8, output.len());
            }
        }
        jint::try_from(output.len()).context("module output is too large for a Java int")
    })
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
fn java_string_array(env: &mut Env, lines: &[String]) -> Result<jobjectArray> {
    let string_class = &*metadata().string;
    let array = env
        .new_object_array(lines.len() as jsize, string_class, JObject::null())
        .context("failed to allocate a Java String[]")?;
    for (index, line) in lines.iter().enumerate() {
        let text = env
            .new_string(line)
            .with_context(|| format!("failed to create Java string {index}"))?;
        let text = text.auto();
        array.set_element(env, index, <JString as AsRef<JObject>>::as_ref(&text))
            .with_context(|| format!("failed to store Java string {index}"))?;
    }
    Ok(array.into_raw())
}

// SAFETY: the caller must check the object's class against the wrapper before calling.
unsafe fn unbox_number(
    env: &mut Env,
    object: &JObject,
    wrapper: &jni_metadata::BoxedNumber,
) -> jni::errors::Result<Val> {
    Ok(match unsafe { wrapper.unbox.call(env, object, []) }? {
        JValueOwned::Int(value) => Val::I32(value),
        JValueOwned::Long(value) => Val::I64(value),
        JValueOwned::Float(value) => Val::F32(value.to_bits()),
        JValueOwned::Double(value) => Val::F64(value.to_bits()),
        _ => unreachable!("cached numeric accessor returns a number"),
    })
}

/// Reads the numeric arguments of `callGeneric` into Wasmtime values.
fn read_generic_args(env: &mut Env, args: &JObjectArray) -> Result<Vec<Val>> {
    if args.is_null() {
        bail!("args must not be null");
    }
    let length = args.len(env).context("failed to read the args length")?;
    let types = metadata();
    let wrappers = [&types.integer, &types.long, &types.float, &types.double];
    let mut values = Vec::with_capacity(length as usize);
    for index in 0..length {
        let element = args.get_element(env, index)
            .with_context(|| format!("failed to read args[{index}]"))?
            .auto();
        if element.is_null() {
            bail!("argument {index} is null (expected Integer, Long, Float or Double)");
        }
        let mut value = None;
        for wrapper in wrappers {
            if env.is_instance_of(&*element, wrapper.unbox.class())? {
                // SAFETY: the wrapper class was checked, and unboxing takes no arguments.
                value = Some(unsafe { unbox_number(env, &element, wrapper) }?);
                break;
            }
        }
        values.push(value.with_context(|| format!(
            "argument {index} has an unsupported type (expected Integer, Long, Float or Double)"
        ))?);
    }
    Ok(values)
}

/// Boxes Wasmtime result values into a Java Object[].
fn box_java_results<'local>(env: &mut Env<'local>, results: &[Val]) -> jni::errors::Result<JObjectArray<'local>> {
    let types = metadata();
    let object_class = &*types.object;
    let array = env.new_object_array(results.len() as jsize, object_class, JObject::null())?;
    for (index, value) in results.iter().enumerate() {
        let (wrapper, value) = match value {
            Val::I32(value) => (&types.integer, JValue::Int(*value)),
            Val::I64(value) => (&types.long, JValue::Long(*value)),
            Val::F32(bits) => (&types.float, JValue::Float(f32::from_bits(*bits))),
            Val::F64(bits) => (&types.double, JValue::Double(f64::from_bits(*bits))),
            other => return Err(jni::errors::Error::ParseFailed(format!("unsupported result value type: {other:?}"))),
        };
        // SAFETY: each wrapper is paired with its cached valueOf parameter type.
        let boxed = unsafe { wrapper.box_value(env, value) }?;
        let boxed = boxed.auto();
        array.set_element(env, index, &*boxed)?;
    }
    Ok(array)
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
fn read_optional_global_ref(env: &mut Env, obj: &JObject, label: &str) -> Result<Option<Arc<GlobalObject>>> {
    if obj.is_null() {
        return Ok(None);
    }
    if !env.is_instance_of(obj, metadata().consumer_accept.class())? {
        bail!("{label} must implement java.util.function.Consumer");
    }
    let gref = env
        .new_global_ref(obj)
        .with_context(|| format!("failed to create a global reference for {label}"))?;
    Ok(Some(Arc::new(gref)))
}

fn read_optional_cache_dir(env: &mut Env, cache_dir: &JString) -> Result<Option<std::path::PathBuf>> {
    if cache_dir.is_null() {
        return Ok(None);
    }
    let path_str = read_string(env, cache_dir)?;
    if path_str.is_empty() {
        return Ok(None);
    }
    Ok(Some(std::path::PathBuf::from(path_str)))
}

fn validate_wasi_strings(args: &[String], vars: &[(String, String)]) -> Result<()> {
    for (index, arg) in args.iter().enumerate() {
        if arg.contains('\0') {
            bail!("wasiArgs[{index}] must not contain NUL");
        }
    }
    for (index, (key, value)) in vars.iter().enumerate() {
        if key.is_empty() || key.contains('=') {
            bail!("invalid WASI environment variable key: `{key}`");
        }
        if key.contains('\0') {
            bail!("wasiEnvKeys[{index}] must not contain NUL");
        }
        if value.contains('\0') {
            bail!("wasiEnvValues[{index}] must not contain NUL");
        }
    }
    Ok(())
}

fn read_wasi_config(
    env: &mut Env,
    enabled: jboolean,
    args: &JObjectArray<JString>,
    env_keys: &JObjectArray<JString>,
    env_values: &JObjectArray<JString>,
    capture_output: jboolean,
    max_output_bytes: jint,
    allow_clock: jboolean,
    allow_random: jboolean,
    on_stdout: &JObject,
    on_stderr: &JObject,
) -> Result<Option<WasiConfig>> {
    if enabled == JNI_FALSE {
        return Ok(None);
    }
    let max_output = usize::try_from(max_output_bytes)
        .map_err(|_| anyhow!("maxOutputBytes must not be negative, got {max_output_bytes}"))?;

    let mut parsed_args = Vec::new();
    if !args.is_null() {
        let len = args.len(env)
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
        let key_len = env_keys.len(env)
            .context("failed to read wasiEnvKeys length")?;
        let val_len = env_values.len(env)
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
            parsed_env.push((key, value));
        }
    }
    validate_wasi_strings(&parsed_args, &parsed_env)?;

    let stdout_cb = read_optional_global_ref(env, on_stdout, "wasiOnStdout")?;
    let stderr_cb = read_optional_global_ref(env, on_stderr, "wasiOnStderr")?;

    Ok(Some(WasiConfig {
        args: parsed_args,
        env: parsed_env,
        capture_output: capture_output != JNI_FALSE,
        max_output_bytes: max_output,
        allow_clock: allow_clock != JNI_FALSE,
        allow_random: allow_random != JNI_FALSE,
        on_stdout: stdout_cb,
        on_stderr: stderr_cb,
    }))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_load<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    wasm_bytes: JByteArray<'local>,
    fuel_limit: jlong,
    timeout_millis: jlong,
    memory_limit_bytes: jlong,
    max_module_bytes: jlong,
    host_modules: JObjectArray<'local, JString<'local>>,
    host_names: JObjectArray<'local, JString<'local>>,
    host_kinds: JIntArray<'local>,
    host_callbacks: JObjectArray<'local>,
    host_param_sigs: JObjectArray<'local, JString<'local>>,
    host_result_sigs: JObjectArray<'local, JString<'local>>,
    wasi_enabled: jboolean,
    wasi_args: JObjectArray<'local, JString<'local>>,
    wasi_env_keys: JObjectArray<'local, JString<'local>>,
    wasi_env_values: JObjectArray<'local, JString<'local>>,
    wasi_capture_output: jboolean,
    wasi_max_output_bytes: jint,
    wasi_allow_clock: jboolean,
    wasi_allow_random: jboolean,
    wasi_on_stdout: JObject<'local>,
    wasi_on_stderr: JObject<'local>,
    cache_dir: JString<'local>,
    debug_info: jboolean,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit);
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        let host_functions = read_host_functions(
            env,
            &host_modules,
            &host_names,
            &host_kinds,
            &host_callbacks,
            &host_param_sigs,
            &host_result_sigs,
        )?;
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
            &wasi_on_stdout,
            &wasi_on_stderr,
        )?;
        let cache_path = read_optional_cache_dir(env, &cache_dir)?;
        load_impl(
            &bytes,
            fuel_limit,
            timeout_ms,
            memory_limit,
            max_module_bytes,
            &host_functions,
            wasi_config.as_ref(),
            cache_path.as_deref(),
            debug_info != JNI_FALSE,
        )
    })
}

/// `static native boolean reload(...)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_reload<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    wasm_bytes: JByteArray<'local>,
    fuel_limit: jlong,
    timeout_millis: jlong,
    memory_limit_bytes: jlong,
    max_module_bytes: jlong,
    host_modules: JObjectArray<'local, JString<'local>>,
    host_names: JObjectArray<'local, JString<'local>>,
    host_kinds: JIntArray<'local>,
    host_callbacks: JObjectArray<'local>,
    host_param_sigs: JObjectArray<'local, JString<'local>>,
    host_result_sigs: JObjectArray<'local, JString<'local>>,
    wasi_enabled: jboolean,
    wasi_args: JObjectArray<'local, JString<'local>>,
    wasi_env_keys: JObjectArray<'local, JString<'local>>,
    wasi_env_values: JObjectArray<'local, JString<'local>>,
    wasi_capture_output: jboolean,
    wasi_max_output_bytes: jint,
    wasi_allow_clock: jboolean,
    wasi_allow_random: jboolean,
    wasi_on_stdout: JObject<'local>,
    wasi_on_stderr: JObject<'local>,
    cache_dir: JString<'local>,
    debug_info: jboolean,
) -> jboolean {
    jni_guard(&mut env, JNI_FALSE, |env| {
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit);
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        let host_functions = read_host_functions(
            env,
            &host_modules,
            &host_names,
            &host_kinds,
            &host_callbacks,
            &host_param_sigs,
            &host_result_sigs,
        )?;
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
            &wasi_on_stdout,
            &wasi_on_stderr,
        )?;
        let cache_path = read_optional_cache_dir(env, &cache_dir)?;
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
                cache_path.as_deref(),
                debug_info != JNI_FALSE,
            )? {
                JNI_TRUE
            } else {
                JNI_FALSE
            },
        )
    })
}

/// `static native long compile(byte[] wasmBytes, long maxModuleBytes, String cacheDir, boolean debugInfo)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_compile<'local>(
    env: EnvUnowned<'local>,
    class: JClass<'local>,
    wasm_bytes: JByteArray<'local>,
    max_module_bytes: jlong,
    cache_dir: JString<'local>,
    debug_info: jboolean,
) -> jlong {
    Java_dev_wasmcore_internal_NativeBindings_compileWithFuel(
        env, class, wasm_bytes, max_module_bytes, cache_dir, debug_info, 1,
    )
}

/// Compiles the engine variant matching the supplied fuel mode.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_compileWithFuel<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    wasm_bytes: JByteArray<'local>,
    max_module_bytes: jlong,
    cache_dir: JString<'local>,
    debug_info: jboolean,
    fuel_limit: jlong,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        let bytes = read_bytes(env, &wasm_bytes)?;
        let max_module_bytes = parse_max_module_bytes(max_module_bytes)?;
        let cache_path = read_optional_cache_dir(env, &cache_dir)?;
        compile_impl(
            &bytes, max_module_bytes, cache_path.as_deref(), parse_fuel_limit(fuel_limit),
            debug_info != JNI_FALSE,
        )
    })
}

/// `static native long instantiateCompiled(...)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_instantiateCompiled<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    compiled_handle: jlong,
    fuel_limit: jlong,
    timeout_millis: jlong,
    memory_limit_bytes: jlong,
    host_modules: JObjectArray<'local, JString<'local>>,
    host_names: JObjectArray<'local, JString<'local>>,
    host_kinds: JIntArray<'local>,
    host_callbacks: JObjectArray<'local>,
    host_param_sigs: JObjectArray<'local, JString<'local>>,
    host_result_sigs: JObjectArray<'local, JString<'local>>,
    wasi_enabled: jboolean,
    wasi_args: JObjectArray<'local, JString<'local>>,
    wasi_env_keys: JObjectArray<'local, JString<'local>>,
    wasi_env_values: JObjectArray<'local, JString<'local>>,
    wasi_capture_output: jboolean,
    wasi_max_output_bytes: jint,
    wasi_allow_clock: jboolean,
    wasi_allow_random: jboolean,
    wasi_on_stdout: JObject<'local>,
    wasi_on_stderr: JObject<'local>,
    debug_info: jboolean,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        let fuel_limit = parse_fuel_limit(fuel_limit);
        let timeout_ms = parse_timeout_millis(timeout_millis)?;
        let memory_limit = parse_memory_limit(memory_limit_bytes)?;
        let host_functions = read_host_functions(
            env,
            &host_modules,
            &host_names,
            &host_kinds,
            &host_callbacks,
            &host_param_sigs,
            &host_result_sigs,
        )?;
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
            &wasi_on_stdout,
            &wasi_on_stderr,
        )?;
        instantiate_compiled_impl(
            compiled_handle,
            fuel_limit,
            timeout_ms,
            memory_limit,
            &host_functions,
            wasi_config.as_ref(),
            debug_info != JNI_FALSE,
        )
    })
}

/// `static native long lastConsumedFuel(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_lastConsumedFuel<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlong {
    jni_guard(&mut env, 0, |_env| {
        let consumed = last_consumed_fuel_impl(handle)?;
        Ok(jlong::try_from(consumed).unwrap_or(jlong::MAX))
    })
}

/// `static native byte[] drainStdout(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_drainStdout<'local>(
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_resolveFunction<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    name: JString<'local>,
) -> jlong {
    jni_guard(&mut env, 0, |env| {
        let name = read_string(env, &name)?;
        with_instance(handle, |instance| instance.resolve_function(name))
    })
}

// Each generated JNI entry takes primitives and selects the prevalidated TypedFunc.
macro_rules! resolved_primitive_call {
    ($symbol:ident, $variant:ident, ($($arg:ident: $ty:ty),*) => $args:expr, $ret:ty, $error:expr) => {
        #[unsafe(no_mangle)]
        pub extern "system" fn $symbol<'local>(
            mut env: EnvUnowned<'local>,
            _class: JClass<'local>,
            handle: jlong,
            id: jlong,
            $($arg: $ty,)*
        ) -> $ret {
            jni_guard(&mut env, $error, |_| with_instance(handle, |instance| {
                let entry = instance.resolved_function(id)?;
                let ResolvedCall::$variant(func) = &entry.call else {
                    bail!("incompatible resolved call signature for {:?}", entry.name);
                };
                let func = func.clone();
                let _timed = TimedCallGuard::enter(instance.timeout_ms > 0);
                instance.prepare_call(true)?;
                let result = from_wasmtime(func.call(&mut instance.store, $args));
                instance.record_consumed_fuel();
                result.map_err(|error| {
                    let name = &instance.resolved[id as u32 as usize].name;
                    instance.classify_call_error(name, error)
                })
            }))
        }
    };
}

resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callVoidById, Void, () => (), (), ());
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callInt0ById, Int0, () => (), jint, 0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callInt1ById, Int1, (a: jint) => a, jint, 0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callIntById, Int2, (a: jint, b: jint) => (a, b), jint, 0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callLong0ById, Long0, () => (), jlong, 0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callLong1ById, Long1, (a: jlong) => a, jlong, 0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callLongById, Long2, (a: jlong, b: jlong) => (a, b), jlong, 0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callDouble0ById, Double0, () => (), jdouble, 0.0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callDouble1ById, Double1, (a: jdouble) => a, jdouble, 0.0);
resolved_primitive_call!(Java_dev_wasmcore_internal_NativeBindings_callDoubleById, Double2, (a: jdouble, b: jdouble) => (a, b), jdouble, 0.0);

/// `static native int callInt(long handle, String funcName, int a, int b)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callInt<'local>(
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    args: JObjectArray<'local>,
) -> jobjectArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let func_name = read_string(env, &func_name)?;
        let args = read_generic_args(env, &args)?;
        let results = call_generic_impl(handle, &func_name, &args)?;
        Ok(box_java_results(env, &results)?.into_raw())
    })
}

/// `static native String[] exports(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_exports<'local>(
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jint,
    length: jint,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        with_instance(handle, |instance| copy_to_java_array(env, instance.read_memory(offset, length)?))
    })
}

/// `static native void writeMemory(long handle, int offset, byte[] data)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_writeMemory<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jint,
    data: JByteArray<'local>,
) {
    jni_guard(&mut env, (), |env| {
        let length = java_array_length(env, &data)?;
        with_instance(handle, |instance| {
            copy_from_java_array(env, &data, instance.write_memory(offset, length)?)
        })
    })
}

/// `static native long memorySize(long handle)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_memorySize<'local>(
    mut env: EnvUnowned<'local>,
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
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    size: jint,
) -> jint {
    jni_guard(&mut env, 0, |_env| allocate_impl(handle, size))
}

/// `static native byte[] callBytes(long handle, String funcName, byte[] input)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callBytes<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    func_name: JString<'local>,
    input: JByteArray<'local>,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        let func_name = read_string(env, &func_name)?;
        call_bytes_array(env, handle, FunctionTarget::Name(&func_name), &input)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callBytesById<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    id: jlong,
    input: JByteArray<'local>,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        call_bytes_array(env, handle, FunctionTarget::Id(id), &input)
    })
}

/// `static native int callBytesDirect(long handle, String funcName, ByteBuffer input,
/// int inputOffset, int inputLength, ByteBuffer output, int outputOffset, int outputLength)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callBytesDirect<'local>(
    mut env: EnvUnowned<'local>,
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
            FunctionTarget::Name(&func_name),
            &input_buffer,
            input_offset,
            input_length,
            &output_buffer,
            output_offset,
            output_length,
        )
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_callBytesDirectById<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    id: jlong,
    input_buffer: JByteBuffer<'local>,
    input_offset: jint,
    input_length: jint,
    output_buffer: JByteBuffer<'local>,
    output_offset: jint,
    output_length: jint,
) -> jint {
    jni_guard(&mut env, 0, |env| {
        call_bytes_direct_impl(
            env,
            handle,
            FunctionTarget::Id(id),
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
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    offset: jint,
    length: jint,
) -> jbyteArray {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        with_host_memory_view(|memory| copy_to_java_array(env, read_memory_region(memory, offset, length)?))
    })
}

/// `static native void hostWriteMemory(int offset, byte[] data)`
///
/// Used by `dev.wasmcore.WasmHostContext` from inside a memory-aware host callback.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_hostWriteMemory<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    offset: jint,
    data: JByteArray<'local>,
) {
    jni_guard(&mut env, (), |env| {
        let length = java_array_length(env, &data)?;
        with_host_memory_view(|memory| {
            copy_from_java_array(env, &data, write_memory_region(memory, offset, length)?)
        })
    })
}

/// Finds the exact Wasmtime entry in the runtime manifest's dependency table.
fn wasmtime_dependency_line(manifest: &str) -> Option<&str> {
    manifest
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .skip_while(|line| {
            let (header, _) = line.split_once('#').unwrap_or((line, ""));
            header.trim_end() != "[dependencies]"
        })
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .find(|line| {
            line.split_once('=')
                .is_some_and(|(key, _)| key.trim() == "wasmtime")
        })
}

fn wasmtime_version_from_manifest(manifest: &str) -> Option<&str> {
    let (_, spec) = wasmtime_dependency_line(manifest)?.split_once('=')?;
    let spec = spec.trim_start();
    let version = if let Some(fields) = spec.strip_prefix('{') {
        fields
            .split(',')
            .filter_map(|field| field.split_once('='))
            .find(|(key, _)| key.trim() == "version")?
            .1
            .trim_start()
    } else {
        spec
    };
    let (version, _) = version.strip_prefix('"')?.split_once('"')?;
    Some(version)
}

/// Reports the Wasmtime version from the manifest embedded at build time.
fn wasmtime_version() -> &'static str {
    wasmtime_version_from_manifest(include_str!("../Cargo.toml")).unwrap_or("unknown")
}

/// `static native String wasmtimeVersion()`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_wasmtimeVersion<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jni::sys::jstring {
    jni_guard(&mut env, std::ptr::null_mut(), |env| {
        Ok(env
            .new_string(wasmtime_version())
            .context("failed to allocate Wasmtime version string")?
            .into_raw())
    })
}

/// `static native long hostMemorySize()`
///
/// Used by `dev.wasmcore.WasmHostContext` from inside a memory-aware host callback.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_hostMemorySize<'local>(
    mut env: EnvUnowned<'local>,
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

    #[test]
    fn clearing_host_memory_hides_and_restores_the_outer_view() {
        let mut module_a = [1, 2, 3];
        {
            let _outer = HostMemoryGuard::enter(module_a.as_mut_ptr(), module_a.len());
            assert_eq!(with_host_memory_view(|memory| Ok(memory[0])).unwrap(), 1);
            {
                let _inner = HostMemoryGuard::clear();
                assert!(with_host_memory_view(|memory| Ok(memory.len())).is_err());
            }
            with_host_memory_view(|memory| {
                memory[0] = 4;
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(module_a, [4, 2, 3]);
        assert!(with_host_memory_view(|memory| Ok(memory.len())).is_err());
    }

    #[test]
    fn wasi_strings_reject_embedded_nul() {
        for (args, vars, label) in [
            (vec!["arg\0tail".into()], vec![], "wasiArgs[0]"),
            (
                vec![],
                vec![("KEY\0TAIL".into(), "value".into())],
                "wasiEnvKeys[0]",
            ),
            (
                vec![],
                vec![("KEY".into(), "val\0ue".into())],
                "wasiEnvValues[0]",
            ),
        ] {
            let error = validate_wasi_strings(&args, &vars).unwrap_err();
            assert_eq!(error.to_string(), format!("{label} must not contain NUL"));
        }
        for key in ["", "KEY=VALUE"] {
            assert!(validate_wasi_strings(&[], &[(key.into(), "value".into())]).is_err());
        }
        validate_wasi_strings(&["".into()], &[("KEY".into(), "a=b".into())]).unwrap();
    }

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
            None,
         false,)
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
            None,
         false,)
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
            None,
         false,)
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
            None,
         false,)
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
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None, None, false)
            .unwrap();
        let error = call_int_impl(handle, "spin", 0, 0).unwrap_err();
        let fuel = error.downcast_ref::<FuelExhausted>().unwrap();
        assert_eq!(fuel.limit, 1_000);
        assert!(error.to_string().contains("limit of 1000 units"), "{error}");

        // Other calls still start from the same (small) budget and succeed.
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        unload_impl(handle);

    }

    #[test]
    fn unlimited_instances_use_a_matching_engine_without_fuel() {
        let bytes = TYPED_WAT.as_bytes();
        let compiled = compile_impl(bytes, DEFAULT_MAX_MODULE_BYTES, None, 0, false).unwrap();
        let entry = compiled_modules().get_cloned(compiled).unwrap();
        assert!(Engine::same(entry.initial.engine(), engine_for(0, false).unwrap()));
        let handle = instantiate_compiled_impl(compiled, 0, 60, DEFAULT_MEMORY_LIMIT_BYTES, &[], None, false)
            .unwrap();
        release_compiled_impl(compiled);
        with_instance(handle, |instance| {
            assert!(Engine::same(instance.store.engine(), engine_for(0, false)?));
            assert!(!Engine::same(instance.store.engine(), engine()?));
            assert!(instance.store.get_fuel().is_err());
            Ok(())
        }).unwrap();
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        assert_eq!(last_consumed_fuel_impl(handle).unwrap(), 0);
        assert!(call_int_impl(handle, "spin", 0, 0).unwrap_err().is::<CallTimeout>());
        assert!(reload_impl(handle, bytes, 1, 0, DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES, &[], None, None, false).unwrap_err().is::<LoadFailure>());
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        unload_impl(handle);
    }

    #[test]
    fn resolved_slots_are_reused_within_a_generation() {
        let bytes = TYPED_WAT.as_bytes();
        let handle = load(bytes);
        let id = with_instance(handle, |instance| {
            let id = instance.resolve_function("mul64".to_owned())?;
            assert_eq!(instance.resolve_function("mul64".to_owned())?, id);
            assert!(matches!(instance.resolved_function(id)?.call, ResolvedCall::Long2(_)));
            Ok(id)
        }).unwrap();
        assert!(reload_impl(handle, bytes, DEFAULT_FUEL_PER_CALL, 0, DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES, &[], None, None, false).unwrap());
        with_instance(handle, |instance| {
            let new_id = instance.resolve_function("mul64".to_owned())?;
            assert_eq!(new_id as u32, id as u32);
            assert_ne!(new_id, id);
            assert!(instance.resolved_function(id).is_err());
            Ok(())
        }).unwrap();
        unload_impl(handle);
    }

    #[test]
    fn wall_clock_timeout_interrupts_runaway_guests() {
        // Huge fuel budget so that only the wall-clock timeout can stop the loop.
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000_000_000_000, 120, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None, None, false)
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
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000_000_000_000, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None, None, false)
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
        let handle = load_impl(MEMORY_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, 64 * 1024, DEFAULT_MAX_MODULE_BYTES, &[], None, None, false)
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
        let error = load_impl(two_pages.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, 64 * 1024, DEFAULT_MAX_MODULE_BYTES, &[], None, None, false).unwrap_err();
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
        let error = load_impl(b"\0asm not really", DEFAULT_FUEL_PER_CALL, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None, None, false)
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
    fn invoke_bytes_cancels_before_the_target_runs() {
        let wat = r#"(module
            (memory (export "memory") 1)
            (func (export "wasmcore_alloc") (param i32) (result i32) i32.const 16)
            (func (export "spin") (param i32 i32) (result i64)
                (loop $spin (br $spin))
                i64.const 0))"#;
        let handle = load_impl(
            wat.as_bytes(),
            // Keep the regression bounded even if the untimed loop starts running.
            10_000,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
            None,
            None,
            false,
        )
        .unwrap();
        let result = with_instance(handle, |instance| {
            let id = instance.resolve_function("spin".to_owned())?;
            for target in [FunctionTarget::Name("spin"), FunctionTarget::Id(id)] {
                let error = instance
                    .invoke_bytes(target, 1, |destination| {
                        // Allocation has returned and the phase-two deadline is still unarmed.
                        destination.copy_from_slice(b"x");
                        assert!(cancel_impl(handle));
                        Ok(())
                    })
                    .unwrap_err();
                let cancelled = error
                    .downcast_ref::<CallCancelled>()
                    .unwrap_or_else(|| panic!("{error:#}"));
                assert_eq!(cancelled.function, "spin");
                assert!(instance.store.data().interrupt_reason.is_none());
            }
            Ok(())
        });
        unload_impl(handle);
        result.unwrap();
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
        let error = load_impl(IMPORT_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES, &[], None, None, false)
            .unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.contains("instantiate WebAssembly module"), "{message}");
        assert!(message.contains("host_add"), "{message}");
    }

    #[test]
    fn missing_wasi_import_includes_actionable_hint() {
        let wasi_wat = r#"(module
            (import "wasi_snapshot_preview1" "sched_yield" (func $y (result i32)))
            (func (export "run") (result i32) call $y))"#;
        let error = load_impl(
            wasi_wat.as_bytes(),
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
            None,
            None,
         false,)
        .unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.contains("wasi_snapshot_preview1"), "{message}");
        assert!(message.contains("withWasi(WasiOptions.defaults())"), "{message}");
    }

    #[test]
    fn shared_wasi_linker_uses_each_stores_arguments() {
        let wasm = br#"(module
            (import "wasi_snapshot_preview1" "args_sizes_get" (func $sizes (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func (export "argc") (result i32)
                i32.const 0 i32.const 4 call $sizes drop
                i32.const 0 i32.load))"#;
        let handles = [1, 3].map(|count| {
            std::thread::spawn(move || {
                let config = WasiConfig {
                    args: vec!["arg".to_owned(); count],
                    env: Vec::new(),
                    capture_output: false,
                    max_output_bytes: 0,
                    allow_clock: false,
                    allow_random: false,
                    on_stdout: None,
                    on_stderr: None,
                };
                let handle = load_impl(
                    wasm, 1_000, 0, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_MODULE_BYTES,
                    &[], Some(&config), None, false,
                ).unwrap();
                let argc = call_int0_impl(handle, "argc").unwrap();
                unload_impl(handle);
                assert_eq!(argc as usize, count);
            })
        });
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn wasmtime_version_is_non_empty() {
        let v = wasmtime_version();
        assert!(!v.is_empty() && v != "unknown", "unexpected version: {v}");
    }

    #[test]
    fn wasmtime_parser_matches_only_the_exact_dependency() {
        let manifest = r#"
[package]
wasmtime = "1.0"

[dev-dependencies]
wasmtime = "2.0"

[dependencies] # Runtime dependencies
# wasmtime = "0.0"
wasmtime-wasi = "99.0"
  wasmtime = "52.0.1"

[profile.release]
wasmtime = "3.0"
"#;
        assert_eq!(
            wasmtime_dependency_line(manifest),
            Some(r#"wasmtime = "52.0.1""#)
        );
        assert_eq!(wasmtime_version_from_manifest(manifest), Some("52.0.1"));
        assert_eq!(
            wasmtime_version_from_manifest(
                "[dependencies]\nwasmtime = { version = \"52.0.1\", features = [] }"
            ),
            Some("52.0.1")
        );
        assert_eq!(
            wasmtime_dependency_line(
                "[dependencies]\nwasmtime-wasi = \"99.0\"\n[dev-dependencies]\nwasmtime = \"2.0\""
            ),
            None
        );
    }

    #[test]
    fn trap_includes_wasm_backtrace_with_function_names() {
        let wat = r#"(module
            (func $inner
                unreachable)
            (func $middle
                call $inner)
            (func (export "outer")
                call $middle))"#;
        let handle = load(wat.as_bytes());
        let error = call_void_impl(handle, "outer").unwrap_err();
        let rendered = format!("{error:#}");
        assert!(rendered.contains("wasm backtrace:"), "{rendered}");
        assert!(rendered.contains("inner"), "{rendered}");
        assert!(rendered.contains("middle"), "{rendered}");
        assert!(rendered.contains("outer"), "{rendered}");
        unload_impl(handle);
    }

    #[test]
    fn debug_engine_is_isolated_from_release_engine() {
        let rel = engine_for(1, false).unwrap();
        let dbg = engine_for(1, true).unwrap();
        assert!(!Engine::same(rel, dbg));
        let rel_fast = engine_for(0, false).unwrap();
        let dbg_fast = engine_for(0, true).unwrap();
        assert!(!Engine::same(rel_fast, dbg_fast));
    }

    #[test]
    fn cross_thread_cancel_aborts_untimed_unlimited_loop_promptly() {
        let handle = load_impl(
            TYPED_WAT.as_bytes(),
            0, // unlimited fuel (FAST_ENGINE)
            0, // no timeout -> epoch ticker stays parked
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
            None,
            None,
         false,)
        .unwrap();
        let worker = std::thread::spawn(move || call_int_impl(handle, "spin", 0, 0));
        std::thread::sleep(Duration::from_millis(60));
        let started = Instant::now();
        assert!(cancel_impl(handle));
        let error = worker.join().expect("worker must not panic").unwrap_err();
        let elapsed = started.elapsed();
        assert!(error.downcast_ref::<CallCancelled>().is_some(), "{error:#}");
        assert!(elapsed < Duration::from_secs(2), "cancel took too long: {elapsed:?}");
        unload_impl(handle);
    }

    #[test]
    fn staggered_concurrent_timeouts_fire_independently() {
        let short_handle = load_impl(
            TYPED_WAT.as_bytes(),
            0,
            40,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
            None,
            None,
         false,)
        .unwrap();
        let long_handle = load_impl(
            TYPED_WAT.as_bytes(),
            0,
            400,
            DEFAULT_MEMORY_LIMIT_BYTES,
            DEFAULT_MAX_MODULE_BYTES,
            &[],
            None,
            None,
         false,)
        .unwrap();

        let start = Instant::now();
        let t_short = std::thread::spawn(move || (start.elapsed(), call_int_impl(short_handle, "spin", 0, 0)));
        let t_long = std::thread::spawn(move || (start.elapsed(), call_int_impl(long_handle, "spin", 0, 0)));

        let short_res = t_short.join().unwrap().1;
        let short_elapsed = start.elapsed();
        assert!(short_res.unwrap_err().downcast_ref::<CallTimeout>().is_some());
        assert!(short_elapsed < Duration::from_millis(300), "short timeout starved: {short_elapsed:?}");

        let long_res = t_long.join().unwrap().1;
        let long_elapsed = start.elapsed();
        assert!(long_res.unwrap_err().downcast_ref::<CallTimeout>().is_some());
        assert!(long_elapsed >= Duration::from_millis(300), "long timeout fired early: {long_elapsed:?}");

        unload_impl(short_handle);
        unload_impl(long_handle);
    }

    #[test]
    fn concurrent_aot_cache_compilation_is_race_free() {
        let dir = std::env::temp_dir().join(format!("wasmcore-concurrent-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bytes = TYPED_WAT.as_bytes().to_vec();

        let mut threads = Vec::new();
        for _ in 0..8 {
            let dir_c = dir.clone();
            let bytes_c = bytes.clone();
            threads.push(std::thread::spawn(move || {
                let h = compile_impl(&bytes_c, DEFAULT_MAX_MODULE_BYTES, Some(&dir_c), 1, false).unwrap();
                let inst = instantiate_compiled_impl(
                    h, 0, 0, DEFAULT_MEMORY_LIMIT_BYTES, &[], None
                , false).unwrap();
                assert_eq!(call_long_impl(inst, "mul64", 6, 7).unwrap(), 42);
                unload_impl(inst);
                release_compiled_impl(h);
            }));
        }
        for t in threads {
            t.join().expect("concurrent cache compile panicked");
        }
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries.iter().all(|path| path.extension().is_some_and(|ext| ext == "cwasm")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_lifecycle_chaos_does_not_deadlock_or_crash() {
        let mut threads = Vec::new();
        for tid in 0..6 {
            threads.push(std::thread::spawn(move || {
                let h = load_impl(
                    ADD_WAT.as_bytes(),
                    DEFAULT_FUEL_PER_CALL,
                    200,
                    DEFAULT_MEMORY_LIMIT_BYTES,
                    DEFAULT_MAX_MODULE_BYTES,
                    &[],
                    None,
                    None,
                 false,)
                .unwrap();
                for iter in 0..25 {
                    let _ = call_int_impl(h, "add", tid, iter);
                    if iter % 7 == 0 {
                        let _ = reload_impl(
                            h,
                            ADD_PLUS_100_WAT.as_bytes(),
                            DEFAULT_FUEL_PER_CALL,
                            200,
                            DEFAULT_MEMORY_LIMIT_BYTES,
                            DEFAULT_MAX_MODULE_BYTES,
                            &[],
                            None,
                            None,
                         false,);
                    }
                    if iter % 5 == 0 {
                        let _ = cancel_impl(h);
                    }
                }
                unload_impl(h);
                unload_impl(h); // double unload must be safe
                assert!(call_int_impl(h, "add", 1, 2).is_err());
            }));
        }
        for t in threads {
            t.join().expect("lifecycle chaos thread panicked");
        }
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
        let compiled = compile_impl(ADD_WAT.as_bytes(), DEFAULT_MAX_MODULE_BYTES, None, 1, false).unwrap();
        assert!(compiled > 0);

        let first = instantiate_compiled_impl(
            compiled,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            &[],
            None,
         false,)
        .unwrap();
        let second = instantiate_compiled_impl(
            compiled,
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            &[],
            None,
         false,)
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
         false,)
        .unwrap_err();
        assert!(format!("{:#}", error).contains("compiled module handle"), "{error:#}");
        // Releasing twice is harmless.
        release_compiled_impl(compiled);

        unload_impl(first);
        unload_impl(second);

        // Invalid wasm is rejected at compile time as a load failure; valid handles release cleanly.
        let error = compile_impl(b"not wasm", DEFAULT_MAX_MODULE_BYTES, None, 0, false).unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some());
        let valid = compile_impl(ADD_WAT.as_bytes(), DEFAULT_MAX_MODULE_BYTES, None, 1, false).unwrap();
        release_compiled_impl(valid);
    }

    #[test]
    fn max_module_bytes_is_enforced_at_compile_time() {
        let error = compile_impl(ADD_WAT.as_bytes(), 8, None, 1, false).unwrap_err();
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
            None,
         false,)
        .unwrap_err();
        assert!(error.downcast_ref::<LoadFailure>().is_some());
        assert!(format!("{:#}", error).contains("too large"), "{error:#}");

        let compiled = compile_impl(ADD_WAT.as_bytes(), 1024, None, 1, false).unwrap();
        release_compiled_impl(compiled);
        let loaded = load_impl(
            ADD_WAT.as_bytes(),
            DEFAULT_FUEL_PER_CALL,
            0,
            DEFAULT_MEMORY_LIMIT_BYTES,
            1024,
            &[],
            None,
            None,
         false,)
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
        assert_eq!(parse_fuel_limit(1), 1);
        assert_eq!(parse_fuel_limit(0), 0);
        assert_eq!(parse_fuel_limit(-5), 0);
        assert_eq!(buffer_region("input", 4, 8).unwrap(), (4, 8));
        assert_eq!(buffer_region("input", 0, 0).unwrap(), (0, 0));
        assert!(buffer_region("input", -1, 8).is_err());
        assert!(buffer_region("output", 0, -1).is_err());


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
