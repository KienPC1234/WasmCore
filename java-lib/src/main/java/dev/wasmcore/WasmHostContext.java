package dev.wasmcore;

import dev.wasmcore.internal.NativeBindings;

import java.nio.charset.StandardCharsets;
import java.util.Objects;

/**
 * Access to the calling guest's exported linear memory ({@code memory}), passed to
 * {@link WasmHostFunctionWithMemory} callbacks.
 *
 * <p>The context is only usable on the thread that is executing the host callback and
 * only for the duration of that callback: guest execution is suspended while Java code
 * runs, so the memory view is stable until the callback returns. Using a context after
 * the callback returned (or on another thread) throws a {@link WasmExecutionException}.
 *
 * <p>All offsets are wasm pointers (unsigned 32-bit addresses), so pointers above 2 GiB
 * may appear negative as Java {@code int}s. Every access is bounds-checked.
 */
public final class WasmHostContext {

    /**
     * Creates a context object. Instances are normally created by the native bridge and
     * handed to {@link WasmHostFunctionWithMemory} callbacks; application code does not
     * need to instantiate this class.
     */
    public WasmHostContext() {
    }

    /**
     * Returns the current size of the guest's linear memory in bytes.
     *
     * @return memory size in bytes
     * @throws WasmExecutionException if called outside a memory-aware host callback
     */
    public long memorySizeBytes() {
        return NativeBindings.hostMemorySize();
    }

    /**
     * Copies bytes out of the guest's linear memory.
     *
     * @param offset wasm pointer to start reading at
     * @param length number of bytes to read (must not be negative)
     * @return a new array with the bytes
     * @throws WasmExecutionException   if the range is out of bounds or the context is not active
     * @throws IllegalArgumentException if {@code length} is negative
     */
    public byte[] readMemory(int offset, int length) {
        if (length < 0) {
            throw new IllegalArgumentException("length must not be negative, got " + length);
        }
        return NativeBindings.hostReadMemory(offset, length);
    }

    /**
     * Copies bytes into the guest's linear memory.
     *
     * @param offset wasm pointer to start writing at
     * @param data   bytes to write
     * @throws WasmExecutionException if the range is out of bounds or the context is not active
     * @throws NullPointerException   if {@code data} is {@code null}
     */
    public void writeMemory(int offset, byte[] data) {
        Objects.requireNonNull(data, "data");
        NativeBindings.hostWriteMemory(offset, data);
    }

    /**
     * Reads a UTF-8 string from the guest's linear memory.
     *
     * @param offset wasm pointer to the first byte
     * @param length number of bytes to decode (must not be negative)
     * @return the decoded string
     * @throws WasmExecutionException   if the range is out of bounds or the context is not active
     * @throws IllegalArgumentException if {@code length} is negative
     */
    public String readString(int offset, int length) {
        return new String(readMemory(offset, length), StandardCharsets.UTF_8);
    }

    /**
     * Writes a UTF-8 encoded string into the guest's linear memory.
     *
     * @param offset wasm pointer to start writing at
     * @param value  string to encode and write
     * @throws WasmExecutionException if the range is out of bounds or the context is not active
     * @throws NullPointerException   if {@code value} is {@code null}
     */
    public void writeString(int offset, String value) {
        Objects.requireNonNull(value, "value");
        writeMemory(offset, value.getBytes(StandardCharsets.UTF_8));
    }
}
