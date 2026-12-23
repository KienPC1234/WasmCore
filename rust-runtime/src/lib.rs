//! WasmCore native runtime.
//!
//! A small `cdylib` that embeds [Wasmtime] and exposes a handle-based JNI surface to
//! `dev.wasmcore.internal.NativeBindings` in the Java library. Java never sees a native
//! pointer: modules are addressed through opaque `i64` handles.
//!
//! # Design
//!
//! * One [`Engine`] is shared by every loaded module (a global [`OnceLock`]). It is
//!   configured with `consume_fuel(true)`, so every store must be refilled before each
//!   call and runaway guest code traps instead of hanging the JVM.
//! * Active modules live in a global `RwLock<HashMap<i64, Mutex<WasmInstance>>>`. The map
//!   lock guards the lifetime of a slot; the per-slot mutex guards the Wasmtime [`Store`],
//!   which needs `&mut self` for every operation.
//! * `reload` compiles the replacement outside any lock, then swaps it into the existing
//!   slot under the map's write lock. A failed compile leaves the old instance untouched.
//! * No Rust panic may cross the JNI boundary. Every export runs inside
//!   [`catch_unwind`], and every error (bad WASM, missing export, trap, fuel exhaustion)
//!   is surfaced as `dev.wasmcore.WasmExecutionException`.
//!
//! # Extension points (intentionally not implemented in Milestone 1)
//!
//! * **Host functions** – register them in [`build_linker`]; per-call host state belongs
//!   in [`StoreData`].
//! * **Shared `DirectByteBuffer`** – would add another `call*` export that reads/writes
//!   guest memory directly instead of copying through `byte[]`.
//! * **Per-module configuration** (fuel budget, timeouts via epoch interruption, WASI) –
//!   [`WasmInstance::fuel_limit`] already carries the budget per instance.
//!
//! [Wasmtime]: https://wasmtime.dev

use std::any::Any;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use anyhow::{Context, Result, anyhow, bail};
use jni::JNIEnv;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jint, jlong};
use wasmtime::{Config, Engine, Instance, Linker, Memory, Module, Store, Trap};

/// Fully-qualified JVM class name (slash-separated) used for every runtime failure.
const EXCEPTION_CLASS: &str = "dev/wasmcore/WasmExecutionException";

/// Fuel granted to one host-to-guest call. Execution halts with
/// [`Trap::OutOfFuel`] once the budget is spent.
///
/// This is a safety valve, not a performance limit: legitimate calls simply need to
/// stay under it. It is intentionally generous enough for typical workloads while
/// still terminating a tight infinite loop in a few milliseconds.
const DEFAULT_FUEL_PER_CALL: u64 = 10_000_000;

/// Handle value that means "no module". Real handles start at 1.
const INVALID_HANDLE: i64 = 0;

/// The single Wasmtime engine shared by all modules.
static ENGINE: OnceLock<Engine> = OnceLock::new();

/// Handle table: `handle -> Mutex<WasmInstance>`.
static INSTANCES: OnceLock<RwLock<HashMap<i64, Mutex<WasmInstance>>>> = OnceLock::new();

/// Source of opaque module handles. Handles are never reused, so a stale handle can
/// never accidentally address a newer module.
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

/// Host state attached to each Wasmtime [`Store`].
///
/// Milestone 1 has no host functions, so the state is empty. When host functions are
/// added, anything they need to share with the guest (callback registries, log sinks,
/// memory limits, ...) belongs here and is reachable through
/// `Caller<'_, StoreData>` inside the closure registered in [`build_linker`].
#[derive(Default)]
struct StoreData {}

/// A compiled, instantiated and fuel-enabled WebAssembly module.
struct WasmInstance {
    store: Store<StoreData>,
    instance: Instance,
    /// Fuel budget refilled before each call. Stored per instance so a future API can
    /// configure it per module without touching the call paths.
    fuel_limit: u64,
}

impl WasmInstance {
    /// Refills the store's fuel to this instance's per-call budget.
    fn refill_fuel(&mut self) -> Result<()> {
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
        self.refill_fuel()?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(i32, i32), i32>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (i32, i32) -> i32")
        })?;
        from_wasmtime(func.call(&mut self.store, (a, b)))
            .map_err(|error| classify_call_error(func_name, error))
    }

    /// Calls an exported byte-buffer function.
    ///
    /// # Byte-buffer ABI (Milestone 1)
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
        let input_len = i32::try_from(input.len())
            .context("input buffer is too large for a WebAssembly i32 length")?;

        let memory = self.memory()?;
        let input_ptr: i32 = if input.is_empty() {
            0
        } else {
            self.refill_fuel()?;
            let alloc = from_wasmtime(
                self.instance
                    .get_typed_func::<i32, i32>(&mut self.store, "wasmcore_alloc"),
            )
            .context(
                "module does not export `wasmcore_alloc(i32) -> i32`, which is required to pass non-empty input bytes",
            )?;
            let ptr = from_wasmtime(alloc.call(&mut self.store, input_len))
                .map_err(|error| classify_call_error("wasmcore_alloc", error))?;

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
        // fuel the allocation helper consumed.
        self.refill_fuel()?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(i32, i32), i64>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (i32, i32) -> i64")
        })?;
        let packed = from_wasmtime(func.call(&mut self.store, (input_ptr, input_len)))
            .map_err(|error| classify_call_error(func_name, error))?;

        let (output_ptr, output_len) = unpack_buffer(packed);
        if output_len == 0 {
            return Ok(Vec::new());
        }

        let data = memory.data(&self.store);
        let end = output_ptr
            .checked_add(output_len)
            .context("output buffer address overflow")?;
        let slice = data.get(output_ptr..end).ok_or_else(|| {
            anyhow!(
                "module returned an out-of-bounds output buffer (ptr={output_ptr}, len={output_len}, linear memory is {} bytes)",
                data.len()
            )
        })?;
        Ok(slice.to_vec())
    }
}

/// Decodes a buffer descriptor packed by the guest as `(ptr << 32) | len`.
fn unpack_buffer(packed: i64) -> (usize, usize) {
    let bits = packed as u64;
    let ptr = (bits >> 32) as u32 as usize;
    let len = (bits & 0xFFFF_FFFF) as u32 as usize;
    (ptr, len)
}

// ---------------------------------------------------------------------------
// Engine, linker and instantiation
// ---------------------------------------------------------------------------

/// Converts Wasmtime's own error type into [`anyhow::Error`].
///
/// Wasmtime 52 uses its own `wasmtime::Error` instead of `anyhow::Error`. The
/// conversion preserves the original error value, so traps can still be recovered
/// later with `downcast_ref::<Trap>()`.
fn from_wasmtime<T>(result: wasmtime::Result<T>) -> Result<T> {
    result.map_err(anyhow::Error::from)
}

/// Returns the process-wide Wasmtime engine, creating it on first use.
fn engine() -> Result<&'static Engine> {
    if let Some(engine) = ENGINE.get() {
        return Ok(engine);
    }
    let mut config = Config::new();
    // Fuel metering is what turns `loop {}` in a guest into a catchable trap.
    config.consume_fuel(true);
    let created =
        from_wasmtime(Engine::new(&config)).context("failed to create the Wasmtime engine")?;
    // If another thread won the race to initialize, its engine is kept and ours is
    // dropped; both are equivalent.
    let _ = ENGINE.set(created);
    ENGINE
        .get()
        .ok_or_else(|| anyhow!("Wasmtime engine was not initialized"))
}

/// Builds the [`Linker`] used to instantiate every module.
///
/// **Extension point:** host functions are registered here (e.g.
/// `linker.func_wrap("env", "log", |caller: Caller<'_, StoreData>, ptr: i32, len: i32| ...)`).
/// Milestone 1 deliberately registers none, so a module that imports anything fails
/// to instantiate with a clear `WasmExecutionException`.
fn build_linker(engine: &Engine) -> Result<Linker<StoreData>> {
    Ok(Linker::new(engine))
}

/// Compiles and instantiates `wasm_bytes` in a brand-new store.
///
/// The module's `start` function (if any) runs during instantiation and is covered by
/// the initial fuel budget. No lock is taken here, so compilation never blocks calls
/// to other modules.
fn instantiate(engine: &Engine, wasm_bytes: &[u8]) -> Result<WasmInstance> {
    let module = from_wasmtime(Module::new(engine, wasm_bytes))
        .context("failed to compile WebAssembly module")?;
    let mut store = Store::new(engine, StoreData::default());
    from_wasmtime(store.set_fuel(DEFAULT_FUEL_PER_CALL))
        .context("failed to set the initial fuel budget")?;
    let linker = build_linker(engine)?;
    let instance = from_wasmtime(linker.instantiate(&mut store, &module))
        .context("failed to instantiate WebAssembly module")?;
    Ok(WasmInstance {
        store,
        instance,
        fuel_limit: DEFAULT_FUEL_PER_CALL,
    })
}

// ---------------------------------------------------------------------------
// Handle table
// ---------------------------------------------------------------------------

fn instances() -> &'static RwLock<HashMap<i64, Mutex<WasmInstance>>> {
    INSTANCES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Locks the handle table for reading, recovering from poisoning.
///
/// A panic while a lock is held poisons it; we never want one failed call to
/// permanently disable the runtime, so poisoned guards are recovered instead of
/// panicking.
fn read_instances() -> RwLockReadGuard<'static, HashMap<i64, Mutex<WasmInstance>>> {
    instances()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_instances() -> RwLockWriteGuard<'static, HashMap<i64, Mutex<WasmInstance>>> {
    instances()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_instance(slot: &Mutex<WasmInstance>) -> MutexGuard<'_, WasmInstance> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs `body` against the instance behind `handle`.
///
/// The map's read lock is held for the duration of the call, which keeps the `&Mutex`
/// alive (slots are stored inline, not behind `Arc`) and makes `reload`/`unload` wait
/// for in-flight calls. Calls are always bounded by the fuel budget, so the wait is
/// bounded too.
fn with_instance<T>(handle: i64, body: impl FnOnce(&mut WasmInstance) -> Result<T>) -> Result<T> {
    let map = read_instances();
    let slot = map
        .get(&handle)
        .ok_or_else(|| anyhow!("unknown or already unloaded module handle: {handle}"))?;
    let mut instance = lock_instance(slot);
    body(&mut instance)
}

/// Compiles and instantiates `wasm_bytes`, stores it and returns a fresh handle.
fn load_impl(wasm_bytes: &[u8]) -> Result<i64> {
    let instance = instantiate(engine()?, wasm_bytes)?;
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let mut map = write_instances();
    map.insert(handle, Mutex::new(instance));
    Ok(handle)
}

/// Atomically replaces the instance behind `handle` with a freshly compiled one.
///
/// Returns `Ok(false)` if the handle is not (or no longer) loaded. Compilation errors
/// are returned as `Err` and leave the existing instance running and untouched.
fn reload_impl(handle: i64, wasm_bytes: &[u8]) -> Result<bool> {
    if handle == INVALID_HANDLE {
        bail!("invalid module handle: {handle}");
    }

    // Cheap existence check first so we do not compile for a handle that is gone.
    // The authoritative check happens again under the write lock below.
    if !read_instances().contains_key(&handle) {
        return Ok(false);
    }

    // Compile outside every lock: the old instance keeps serving calls meanwhile.
    let replacement = instantiate(engine()?, wasm_bytes)?;

    let previous = {
        let map = write_instances();
        let Some(slot) = map.get(&handle) else {
            // Unloaded while the replacement was compiling; the replacement is
            // dropped here and the caller learns that nothing was swapped.
            return Ok(false);
        };
        let mut instance = lock_instance(slot);
        // The swap itself is a single pointer-sized replacement under the write lock.
        std::mem::replace(&mut *instance, replacement)
    };

    // The old store/instance is dropped after both locks have been released so its
    // teardown cannot stall other threads.
    drop(previous);
    Ok(true)
}

/// Removes `handle` from the table and drops its instance outside the lock.
///
/// Unloading an unknown or already-unloaded handle is a no-op.
fn unload_impl(handle: i64) {
    let removed = {
        let mut map = write_instances();
        map.remove(&handle)
    };
    drop(removed);
}

fn call_int_impl(handle: i64, func_name: &str, a: i32, b: i32) -> Result<i32> {
    with_instance(handle, |instance| instance.call_int(func_name, a, b))
}

fn call_bytes_impl(handle: i64, func_name: &str, input: &[u8]) -> Result<Vec<u8>> {
    with_instance(handle, |instance| instance.call_bytes(func_name, input))
}

// ---------------------------------------------------------------------------
// Error and panic handling
// ---------------------------------------------------------------------------

/// Turns a Wasmtime call failure into a self-describing error.
fn classify_call_error(func_name: &str, error: anyhow::Error) -> anyhow::Error {
    // `Trap` is `Copy`; copying it out ends the borrow of `error` so the non-trap
    // branch can still attach context to the original error.
    let trap = error.downcast_ref::<Trap>().copied();
    match trap {
        Some(trap @ Trap::OutOfFuel) => anyhow!(
            "WebAssembly fuel exhausted while calling `{func_name}`: execution exceeded the per-call fuel limit of {DEFAULT_FUEL_PER_CALL} units ({trap})"
        ),
        Some(trap) => anyhow!("WebAssembly trap while calling `{func_name}`: {trap}"),
        None => error.context(format!(
            "failed while calling exported function `{func_name}`"
        )),
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

/// Throws `dev.wasmcore.WasmExecutionException` from a native method.
///
/// Any pending JVM exception is cleared first so that this is the exception Java
/// observes. If the class cannot be resolved (for example because the native library
/// is being driven without the Java library on the classpath) we fall back to
/// `RuntimeException` and leave a diagnostic on stderr.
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

/// Guards a native method body: converts errors and panics into a Java exception and
/// returns `on_error` instead of ever unwinding into the JVM.
fn jni_guard<'local, T, F>(env: &mut JNIEnv<'local>, on_error: T, body: F) -> T
where
    F: FnOnce(&mut JNIEnv<'local>) -> Result<T>,
{
    match catch_unwind(AssertUnwindSafe(|| body(env))) {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            // `{:#}` prints the whole context chain ("outer: middle: root cause").
            throw_wasm_exception(env, &format!("{error:#}"));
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

// ---------------------------------------------------------------------------
// JNI exports
//
// Names follow the JNI mangling scheme for `dev.wasmcore.internal.NativeBindings`:
//   Java_<package>_<Class>_<method>
// ---------------------------------------------------------------------------

/// `static native long load(byte[] wasmBytes)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_load<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    wasm_bytes: JByteArray<'local>,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        let bytes = read_bytes(env, &wasm_bytes)?;
        load_impl(&bytes)
    })
}

/// `static native boolean reload(long handle, byte[] wasmBytes)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_reload<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    wasm_bytes: JByteArray<'local>,
) -> jboolean {
    jni_guard(&mut env, JNI_FALSE, |env| {
        let bytes = read_bytes(env, &wasm_bytes)?;
        Ok(if reload_impl(handle, &bytes)? {
            JNI_TRUE
        } else {
            JNI_FALSE
        })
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

// ---------------------------------------------------------------------------
// Unit tests (no JVM required: Wasmtime compiles WAT text directly)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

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

    const ECHO_WAT: &str = r#"(module
        (memory (export "memory") 1)
        (func (export "wasmcore_alloc") (param i32) (result i32)
            i32.const 1024)
        (func (export "echo") (param $ptr i32) (param $len i32) (result i64)
            (i64.or
                (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
                (i64.extend_i32_u (local.get $len)))))"#;

    #[test]
    fn load_call_and_unload() {
        let handle = load_impl(ADD_WAT.as_bytes()).expect("module should load");
        assert!(handle > 0);
        assert_eq!(call_int_impl(handle, "add", 10, 32).unwrap(), 42);

        unload_impl(handle);
        let error = call_int_impl(handle, "add", 1, 2).unwrap_err().to_string();
        assert!(error.contains("unknown or already unloaded"), "{error}");

        // Unloading twice is a harmless no-op.
        unload_impl(handle);
    }

    #[test]
    fn handles_are_unique_and_independent() {
        let first = load_impl(ADD_WAT.as_bytes()).unwrap();
        let second = load_impl(ADD_PLUS_100_WAT.as_bytes()).unwrap();
        assert_ne!(first, second);
        assert_eq!(call_int_impl(first, "add", 1, 2).unwrap(), 3);
        assert_eq!(call_int_impl(second, "add", 1, 2).unwrap(), 103);
        unload_impl(first);
        unload_impl(second);
    }

    #[test]
    fn missing_exports_and_bad_signatures_are_reported() {
        let handle = load_impl(ADD_WAT.as_bytes()).unwrap();
        let missing = format!("{:#}", call_int_impl(handle, "nope", 0, 0).unwrap_err());
        assert!(missing.contains("nope"), "{missing}");
        assert!(missing.contains("(i32, i32) -> i32"), "{missing}");
        unload_impl(handle);
    }

    #[test]
    fn reload_swaps_the_instance_in_place() {
        let handle = load_impl(ADD_WAT.as_bytes()).unwrap();
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 3);

        assert!(reload_impl(handle, ADD_PLUS_100_WAT.as_bytes()).unwrap());
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 103);

        // A failed reload must leave the running instance untouched.
        let error = format!(
            "{:#}",
            reload_impl(handle, b"this is not wasm").unwrap_err()
        );
        assert!(error.contains("compile WebAssembly module"), "{error}");
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 103);

        // Reloading an unknown handle reports "not swapped" rather than failing.
        unload_impl(handle);
        assert!(!reload_impl(handle, ADD_WAT.as_bytes()).unwrap());
    }

    #[test]
    fn traps_are_reported_and_the_instance_stays_usable() {
        let handle = load_impl(TRAP_WAT.as_bytes()).unwrap();

        let divide = call_int_impl(handle, "div", 1, 0).unwrap_err().to_string();
        assert!(divide.contains("WebAssembly trap"), "{divide}");
        assert!(divide.contains("divide by zero"), "{divide}");

        let unreachable = call_int_impl(handle, "boom", 0, 0).unwrap_err().to_string();
        assert!(unreachable.contains("WebAssembly trap"), "{unreachable}");
        assert!(unreachable.contains("unreachable"), "{unreachable}");

        // Traps do not poison the store: the next call works normally.
        assert_eq!(call_int_impl(handle, "add", 10, 32).unwrap(), 42);
        unload_impl(handle);
    }

    #[test]
    fn fuel_limit_terminates_infinite_loops_and_is_refilled_per_call() {
        let handle = load_impl(TRAP_WAT.as_bytes()).unwrap();

        let error = call_int_impl(handle, "spin", 0, 0).unwrap_err().to_string();
        assert!(error.contains("fuel exhausted"), "{error}");
        assert!(
            error.contains(&DEFAULT_FUEL_PER_CALL.to_string()),
            "{error}"
        );

        // The store keeps working after fuel exhaustion because every call starts
        // from a full budget again.
        assert_eq!(call_int_impl(handle, "add", 10, 32).unwrap(), 42);
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 3);
        unload_impl(handle);
    }

    #[test]
    fn invalid_wasm_is_rejected() {
        let error = format!("{:#}", load_impl(b"\0asm not really").unwrap_err());
        assert!(error.contains("compile WebAssembly module"), "{error}");
    }

    #[test]
    fn call_bytes_writes_input_and_reads_the_packed_output() {
        let handle = load_impl(ECHO_WAT.as_bytes()).unwrap();

        assert_eq!(
            call_bytes_impl(handle, "echo", b"hello wasm").unwrap(),
            b"hello wasm"
        );
        // Empty input skips the allocator entirely and a zero-length result is valid.
        assert_eq!(call_bytes_impl(handle, "echo", b"").unwrap(), b"");

        unload_impl(handle);
    }

    #[test]
    fn call_bytes_rejects_modules_without_the_required_exports() {
        let handle = load_impl(ADD_WAT.as_bytes()).unwrap();

        let error = format!(
            "{:#}",
            call_bytes_impl(handle, "echo", b"data").unwrap_err()
        );
        assert!(error.contains("memory"), "{error}");

        let no_alloc = r#"(module
            (memory (export "memory") 1)
            (func (export "echo") (param i32 i32) (result i64) i64.const 0))"#;
        let second = load_impl(no_alloc.as_bytes()).unwrap();
        let error = format!(
            "{:#}",
            call_bytes_impl(second, "echo", b"data").unwrap_err()
        );
        assert!(error.contains("wasmcore_alloc"), "{error}");

        unload_impl(handle);
        unload_impl(second);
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
}
