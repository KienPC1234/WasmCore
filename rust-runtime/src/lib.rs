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
//! * **Host functions**: Java callbacks are registered on the [`Linker`] under their
//!   declared `(module, name)` as `(i32, i32) -> i32` functions. Each closure holds a JNI
//!   global reference to the Java callback; guest invocations attach the current thread
//!   to the JVM, call `invoke(int, int)`, and turn Java exceptions into wasm traps (which
//!   surface as `WasmExecutionException` on the calling Java thread).
//! * No Rust panic may cross the JNI boundary. Every export runs inside
//!   [`catch_unwind`], and every error (bad WASM, missing export, trap, fuel exhaustion,
//!   host-function failure) is surfaced as `dev.wasmcore.WasmExecutionException`.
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
//!   Java callbacks (e.g. a WASI preview1 implementation as an opt-in).
//! * **Other host signatures** – [`invoke_java_host`] currently assumes
//!   `(i32, i32) -> i32`; adding more signatures means a second linker registration path
//!   and matching Java functional interfaces.
//! * **Epoch-based wall-clock timeouts** – fuel bounds executed instructions; epoch
//!   interruption would add a `Config::epoch_interruption(true)` ticker thread for
//!   wall-clock limits.
//!
//! [Wasmtime]: https://wasmtime.dev

use std::any::Any;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use anyhow::{Context, Result, anyhow, bail};
use jni::objects::{GlobalRef, JByteArray, JByteBuffer, JClass, JObjectArray, JString, JValue};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jdouble, jint, jlong, jsize};
use jni::{JNIEnv, JavaVM};
use wasmtime::{Caller, Config, Engine, Instance, Linker, Memory, Module, Store, Trap};

/// Fully-qualified JVM class name (slash-separated) used for every runtime failure.
const EXCEPTION_CLASS: &str = "dev/wasmcore/WasmExecutionException";

/// Fuel budget used by the Rust unit tests. The Java API always passes its own limit
/// (`WasmModuleOptions.DEFAULT_FUEL_LIMIT` by default) through JNI.
#[cfg(test)]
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

/// The JVM the native library is loaded into. Captured on the first `load`/`reload` call
/// and used by host-function closures to attach the calling thread and invoke Java.
static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();

/// Host state attached to each Wasmtime [`Store`].
///
/// The built-in Java host functions keep their JNI global references in the linker
/// closures themselves, so this type is currently empty. It is the designated place for
/// state that future host APIs (WASI contexts, per-store limits, log sinks, ...) need to
/// share with closures registered in [`build_linker`] via `Caller<'_, StoreData>`.
#[derive(Default)]
struct StoreData {}

/// A Java host callback exposed to a guest module under `module.name`.
struct HostFunctionSpec {
    module: String,
    name: String,
    callback: GlobalRef,
}

/// A compiled, instantiated and fuel-enabled WebAssembly module.
struct WasmInstance {
    store: Store<StoreData>,
    instance: Instance,
    /// Fuel budget refilled before each call (configured per module from Java).
    fuel_limit: u64,
    /// Sorted names of every export of the module, for `hasExport` introspection.
    export_names: Vec<String>,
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
            .map_err(|error| classify_call_error(func_name, self.fuel_limit, error))
    }

    /// Calls an exported function with signature `(i64, i64) -> i64`.
    fn call_long(&mut self, func_name: &str, a: i64, b: i64) -> Result<i64> {
        self.refill_fuel()?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(i64, i64), i64>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (i64, i64) -> i64")
        })?;
        from_wasmtime(func.call(&mut self.store, (a, b)))
            .map_err(|error| classify_call_error(func_name, self.fuel_limit, error))
    }

    /// Calls an exported function with signature `(f64, f64) -> f64`.
    fn call_double(&mut self, func_name: &str, a: f64, b: f64) -> Result<f64> {
        self.refill_fuel()?;
        let func = from_wasmtime(
            self.instance
                .get_typed_func::<(f64, f64), f64>(&mut self.store, func_name),
        )
        .with_context(|| {
            format!("failed to resolve export `{func_name}` with signature (f64, f64) -> f64")
        })?;
        from_wasmtime(func.call(&mut self.store, (a, b)))
            .map_err(|error| classify_call_error(func_name, self.fuel_limit, error))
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
            self.refill_fuel()?;
            let alloc = from_wasmtime(
                self.instance
                    .get_typed_func::<i32, i32>(&mut self.store, "wasmcore_alloc"),
            )
            .context(
                "module does not export `wasmcore_alloc(i32) -> i32`, which is required to pass non-empty input bytes",
            )?;
            let ptr = from_wasmtime(alloc.call(&mut self.store, input_len))
                .map_err(|error| classify_call_error("wasmcore_alloc", self.fuel_limit, error))?;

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
            .map_err(|error| classify_call_error(func_name, self.fuel_limit, error))?;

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
}

/// Decodes a buffer descriptor packed by the guest as `(ptr << 32) | len`.
fn unpack_buffer(packed: i64) -> (usize, usize) {
    let bits = packed as u64;
    let ptr = (bits >> 32) as u32 as usize;
    let len = (bits & 0xFFFF_FFFF) as u32 as usize;
    (ptr, len)
}

// ---------------------------------------------------------------------------
// Engine, JVM, linker and instantiation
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
        from_wasmtime(linker.func_wrap(
            &spec.module,
            &spec.name,
            move |_caller: Caller<'_, StoreData>, a: i32, b: i32| -> wasmtime::Result<i32> {
                invoke_java_host(&callback, &name_for_closure, a, b)
            },
        ))
        .with_context(|| format!("failed to register host function `{qualified_name}`"))?;
    }
    Ok(linker)
}

/// Invokes a Java host callback from inside a wasm call.
///
/// The current thread is already attached to the JVM (it entered through a native
/// method), so `attach_current_thread` is cheap. Any Java exception is captured,
/// cleared, and returned as a Wasmtime error so it traps the guest call and is reported
/// as `WasmExecutionException` on the Java side.
fn invoke_java_host(
    callback: &GlobalRef,
    qualified_name: &str,
    a: i32,
    b: i32,
) -> wasmtime::Result<i32> {
    let java_vm = JAVA_VM.get().ok_or_else(|| {
        wasmtime::Error::msg(format!(
            "host function `{qualified_name}` cannot run because the JVM handle is not initialized"
        ))
    })?;
    let mut env = java_vm.attach_current_thread().map_err(|error| {
        wasmtime::Error::msg(format!(
            "host function `{qualified_name}` failed to attach to the JVM: {error}"
        ))
    })?;

    let args = [JValue::Int(a), JValue::Int(b)];
    match env.call_method(callback.as_obj(), "invoke", "(II)I", &args) {
        Ok(value) => value.i().map_err(|error| {
            wasmtime::Error::msg(format!(
                "host function `{qualified_name}` returned an unexpected value: {error}"
            ))
        }),
        Err(error) => {
            if env.exception_check().unwrap_or(false) {
                let description = take_pending_exception(&mut env);
                Err(wasmtime::Error::msg(format!(
                    "host function `{qualified_name}` threw {description}"
                )))
            } else {
                Err(wasmtime::Error::msg(format!(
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

/// Compiles and instantiates `wasm_bytes` in a brand-new store.
///
/// The module's `start` function (if any) runs during instantiation and is covered by
/// the initial fuel budget. No lock is taken here, so compilation never blocks calls
/// to other modules.
fn instantiate(
    engine: &Engine,
    wasm_bytes: &[u8],
    fuel_limit: u64,
    host_functions: &[HostFunctionSpec],
) -> Result<WasmInstance> {
    if fuel_limit == 0 {
        bail!("fuelLimit must be greater than zero");
    }
    let module = from_wasmtime(Module::new(engine, wasm_bytes))
        .context("failed to compile WebAssembly module")?;
    let mut store = Store::new(engine, StoreData::default());
    from_wasmtime(store.set_fuel(fuel_limit)).context("failed to set the initial fuel budget")?;
    let linker = build_linker(engine, host_functions)?;
    let instance = from_wasmtime(linker.instantiate(&mut store, &module))
        .context("failed to instantiate WebAssembly module")?;
    let mut export_names: Vec<String> = module
        .exports()
        .map(|export| export.name().to_owned())
        .collect();
    export_names.sort();
    Ok(WasmInstance {
        store,
        instance,
        fuel_limit,
        export_names,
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
fn load_impl(
    wasm_bytes: &[u8],
    fuel_limit: u64,
    host_functions: &[HostFunctionSpec],
) -> Result<i64> {
    let instance = instantiate(engine()?, wasm_bytes, fuel_limit, host_functions)?;
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let mut map = write_instances();
    map.insert(handle, Mutex::new(instance));
    Ok(handle)
}

/// Atomically replaces the instance behind `handle` with a freshly compiled one.
///
/// Returns `Ok(false)` if the handle is not (or no longer) loaded. Compilation errors
/// are returned as `Err` and leave the existing instance running and untouched.
fn reload_impl(
    handle: i64,
    wasm_bytes: &[u8],
    fuel_limit: u64,
    host_functions: &[HostFunctionSpec],
) -> Result<bool> {
    if handle == INVALID_HANDLE {
        bail!("invalid module handle: {handle}");
    }

    // Cheap existence check first so we do not compile for a handle that is gone.
    // The authoritative check happens again under the write lock below.
    if !read_instances().contains_key(&handle) {
        return Ok(false);
    }

    // Compile outside every lock: the old instance keeps serving calls meanwhile.
    let replacement = instantiate(engine()?, wasm_bytes, fuel_limit, host_functions)?;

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

// ---------------------------------------------------------------------------
// Error and panic handling
// ---------------------------------------------------------------------------

/// Turns a Wasmtime call failure into a self-describing error.
fn classify_call_error(func_name: &str, fuel_limit: u64, error: anyhow::Error) -> anyhow::Error {
    // `Trap` is `Copy`; copying it out ends the borrow of `error` so the non-trap
    // branch can still attach context to the original error.
    let trap = error.downcast_ref::<Trap>().copied();
    match trap {
        Some(trap @ Trap::OutOfFuel) => anyhow!(
            "WebAssembly fuel exhausted while calling `{func_name}`: execution exceeded the per-call fuel limit of {fuel_limit} units ({trap})"
        ),
        Some(trap) => anyhow!("WebAssembly trap while calling `{func_name}`: {trap}"),
        None => error.context(format!("failed while calling exported function `{func_name}`")),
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

fn parse_fuel_limit(fuel_limit: jlong) -> Result<u64> {
    u64::try_from(fuel_limit)
        .ok()
        .filter(|limit| *limit > 0)
        .ok_or_else(|| anyhow!("fuelLimit must be a positive number of fuel units, got {fuel_limit}"))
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
        let staged = unsafe { std::slice::from_raw_parts(input_start as *const u8, input_length) }.to_vec();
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

/// `static native long load(byte[] wasmBytes, long fuelLimit, String[] hostModules,
/// String[] hostNames, Object[] hostCallbacks)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_load<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    wasm_bytes: JByteArray<'local>,
    fuel_limit: jlong,
    host_modules: JObjectArray<'local>,
    host_names: JObjectArray<'local>,
    host_callbacks: JObjectArray<'local>,
) -> jlong {
    jni_guard(&mut env, INVALID_HANDLE, |env| {
        // Capture the JavaVM before any host closure can run.
        let _ = java_vm(env)?;
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let host_functions = read_host_functions(env, &host_modules, &host_names, &host_callbacks)?;
        load_impl(&bytes, fuel_limit, &host_functions)
    })
}

/// `static native boolean reload(long handle, byte[] wasmBytes, long fuelLimit,
/// String[] hostModules, String[] hostNames, Object[] hostCallbacks)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_wasmcore_internal_NativeBindings_reload<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    wasm_bytes: JByteArray<'local>,
    fuel_limit: jlong,
    host_modules: JObjectArray<'local>,
    host_names: JObjectArray<'local>,
    host_callbacks: JObjectArray<'local>,
) -> jboolean {
    jni_guard(&mut env, JNI_FALSE, |env| {
        let _ = java_vm(env)?;
        let bytes = read_bytes(env, &wasm_bytes)?;
        let fuel_limit = parse_fuel_limit(fuel_limit)?;
        let host_functions = read_host_functions(env, &host_modules, &host_names, &host_callbacks)?;
        Ok(if reload_impl(handle, &bytes, fuel_limit, &host_functions)? {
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
// Host-function callbacks are exercised end to end by the JUnit integration tests,
// which are the only place a real JVM is available.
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

    #[test]
    fn load_call_and_unload() {
        let handle = load_impl(ADD_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[])
            .expect("module should load");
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
        let first = load_impl(ADD_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
        let second = load_impl(ADD_PLUS_100_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
        assert_ne!(first, second);
        assert_eq!(call_int_impl(first, "add", 1, 2).unwrap(), 3);
        assert_eq!(call_int_impl(second, "add", 1, 2).unwrap(), 103);
        unload_impl(first);
        unload_impl(second);
    }

    #[test]
    fn missing_exports_and_bad_signatures_are_reported() {
        let handle = load_impl(ADD_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
        let missing = format!("{:#}", call_int_impl(handle, "nope", 0, 0).unwrap_err());
        assert!(missing.contains("nope"), "{missing}");
        assert!(missing.contains("(i32, i32) -> i32"), "{missing}");
        unload_impl(handle);
    }

    #[test]
    fn reload_swaps_the_instance_in_place() {
        let handle = load_impl(ADD_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 3);

        assert!(reload_impl(
            handle,
            ADD_PLUS_100_WAT.as_bytes(),
            DEFAULT_FUEL_PER_CALL,
            &[]
        )
        .unwrap());
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 103);

        // A failed reload must leave the running instance untouched.
        let error = format!(
            "{:#}",
            reload_impl(handle, b"this is not wasm", DEFAULT_FUEL_PER_CALL, &[]).unwrap_err()
        );
        assert!(error.contains("compile WebAssembly module"), "{error}");
        assert_eq!(call_int_impl(handle, "add", 1, 2).unwrap(), 103);

        // Reloading an unknown handle reports "not swapped" rather than failing.
        unload_impl(handle);
        assert!(!reload_impl(handle, ADD_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap());
    }

    #[test]
    fn traps_are_reported_and_the_instance_stays_usable() {
        let handle = load_impl(TRAP_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();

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
        let handle = load_impl(TRAP_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();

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
    fn custom_fuel_limit_is_applied_and_reported() {
        let handle = load_impl(TYPED_WAT.as_bytes(), 1_000, &[]).unwrap();
        let error = call_int_impl(handle, "spin", 0, 0).unwrap_err().to_string();
        assert!(error.contains("fuel exhausted"), "{error}");
        assert!(error.contains("limit of 1000 units"), "{error}");

        // Other calls still start from the same (small) budget and succeed.
        assert_eq!(call_long_impl(handle, "mul64", 6, 7).unwrap(), 42);
        unload_impl(handle);

        // A zero budget is rejected before instantiation.
        let error = format!(
            "{:#}",
            load_impl(TYPED_WAT.as_bytes(), 0, &[]).unwrap_err()
        );
        assert!(error.contains("fuelLimit"), "{error}");
    }

    #[test]
    fn typed_calls_handle_i64_and_f64() {
        let handle = load_impl(TYPED_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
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
        let handle = load_impl(ADD_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
        assert!(has_export_impl(handle, "add").unwrap());
        assert!(!has_export_impl(handle, "missing").unwrap());

        let echo = load_impl(ECHO_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
        assert!(has_export_impl(echo, "memory").unwrap());
        assert!(has_export_impl(echo, "echo").unwrap());
        unload_impl(handle);
        unload_impl(echo);
    }

    #[test]
    fn invalid_wasm_is_rejected() {
        let error = format!(
            "{:#}",
            load_impl(b"\0asm not really", DEFAULT_FUEL_PER_CALL, &[]).unwrap_err()
        );
        assert!(error.contains("compile WebAssembly module"), "{error}");
    }

    #[test]
    fn call_bytes_writes_input_and_reads_the_packed_output() {
        let handle = load_impl(ECHO_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();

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
        let handle = load_impl(ECHO_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();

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
        let handle = load_impl(ADD_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();

        let error = format!("{:#}", call_bytes_impl(handle, "echo", b"data").unwrap_err());
        assert!(error.contains("memory"), "{error}");

        let no_alloc = r#"(module
            (memory (export "memory") 1)
            (func (export "echo") (param i32 i32) (result i64) i64.const 0))"#;
        let second = load_impl(no_alloc.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap();
        let error = format!("{:#}", call_bytes_impl(second, "echo", b"data").unwrap_err());
        assert!(error.contains("wasmcore_alloc"), "{error}");

        unload_impl(handle);
        unload_impl(second);
    }

    #[test]
    fn modules_with_imports_need_host_functions() {
        let error = format!(
            "{:#}",
            load_impl(IMPORT_WAT.as_bytes(), DEFAULT_FUEL_PER_CALL, &[]).unwrap_err()
        );
        assert!(error.contains("instantiate WebAssembly module"), "{error}");
        assert!(error.contains("host_add"), "{error}");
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
    fn buffer_region_validation() {
        assert_eq!(buffer_region("input", 4, 8).unwrap(), (4, 8));
        assert_eq!(buffer_region("input", 0, 0).unwrap(), (0, 0));
        assert!(buffer_region("input", -1, 8).is_err());
        assert!(buffer_region("output", 0, -1).is_err());
        assert_eq!(parse_fuel_limit(1).unwrap(), 1);
        assert!(parse_fuel_limit(0).is_err());
        assert!(parse_fuel_limit(-5).is_err());
    }
}
