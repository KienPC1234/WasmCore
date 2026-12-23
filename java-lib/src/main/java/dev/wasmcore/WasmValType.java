package dev.wasmcore;

/**
 * WebAssembly numeric value types supported by dynamic host functions
 * ({@link HostFunctionBinding#ofDynamic}).
 */
public enum WasmValType {
    /** 32-bit integer ({@link Integer}). */
    I32,
    /** 64-bit integer ({@link Long}). */
    I64,
    /** 32-bit IEEE 754 floating-point ({@link Float}). */
    F32,
    /** 64-bit IEEE 754 floating-point ({@link Double}). */
    F64
}
