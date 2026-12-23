package dev.wasmcore;

import dev.wasmcore.internal.NativeBindings;

import java.nio.ByteBuffer;
import java.util.Objects;

/**
 * A typed export resolved by {@link WasmModule#resolveFunction(String)}. Calls on this
 * handle use the original module's limits, cancellation and re-entrancy checks.
 *
 * <p>Choose the call overload that matches the export's WebAssembly signature.
 * A mismatched overload or a handle invalidated by a successful hot reload throws
 * {@link WasmExecutionException}. Calls after the module closes throw
 * {@link IllegalStateException}. Use {@code resolveFunction} again after reloading.
 */
public final class WasmFunction {
    private final WasmModule module;
    private final long id;

    WasmFunction(WasmModule module, long id) {
        this.module = module;
        this.id = id;
    }

    /** Calls the export with signature {@code () -> ()}. */
    public void callVoid() {
        long handle = module.enterCall("callVoid");
        try {
            NativeBindings.callVoidById(handle, id);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code () -> i32}. */
    public int callInt() {
        long handle = module.enterCall("callInt");
        try {
            return NativeBindings.callInt0ById(handle, id);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code (i32) -> i32}. */
    public int callInt(int a) {
        long handle = module.enterCall("callInt");
        try {
            return NativeBindings.callInt1ById(handle, id, a);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code (i32, i32) -> i32}. */
    public int callInt(int a, int b) {
        long handle = module.enterCall("callInt");
        try {
            return NativeBindings.callIntById(handle, id, a, b);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code () -> i64}. */
    public long callLong() {
        long handle = module.enterCall("callLong");
        try {
            return NativeBindings.callLong0ById(handle, id);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code (i64) -> i64}. */
    public long callLong(long a) {
        long handle = module.enterCall("callLong");
        try {
            return NativeBindings.callLong1ById(handle, id, a);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code (i64, i64) -> i64}. */
    public long callLong(long a, long b) {
        long handle = module.enterCall("callLong");
        try {
            return NativeBindings.callLongById(handle, id, a, b);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code () -> f64}. */
    public double callDouble() {
        long handle = module.enterCall("callDouble");
        try {
            return NativeBindings.callDouble0ById(handle, id);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code (f64) -> f64}. */
    public double callDouble(double a) {
        long handle = module.enterCall("callDouble");
        try {
            return NativeBindings.callDouble1ById(handle, id, a);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Calls the export with signature {@code (f64, f64) -> f64}. */
    public double callDouble(double a, double b) {
        long handle = module.enterCall("callDouble");
        try {
            return NativeBindings.callDoubleById(handle, id, a, b);
        } finally {
            WasmModule.exitCall();
        }
    }

    /** Copies input into guest memory and returns a new array using the WasmCore byte-buffer ABI. */
    public byte[] callBytes(byte[] input) {
        Objects.requireNonNull(input, "input");
        long handle = module.enterCall("callBytes");
        try {
            return NativeBindings.callBytesById(handle, id, input);
        } finally {
            WasmModule.exitCall();
        }
    }

    /**
     * Reads from and writes to the remaining regions of direct buffers using the WasmCore
     * byte-buffer ABI. Advances the output position by the number of bytes written.
     *
     * @return number of bytes written
     */
    public int callBytes(ByteBuffer input, ByteBuffer output) {
        WasmModule.validateDirectBuffers(input, output);
        long handle = module.enterCall("callBytes");
        try {
            int outputOffset = output.position();
            int written = NativeBindings.callBytesDirectById(
                    handle, id, input, input.position(), input.remaining(), output, outputOffset, output.remaining());
            output.position(outputOffset + written);
            return written;
        } finally {
            WasmModule.exitCall();
        }
    }
}
