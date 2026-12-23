package dev.wasmcore;

import java.nio.file.Path;

/**
 * Immutable snapshot of the active WasmCore native runtime environment.
 *
 * <p>Returned by {@link WasmCore#runtimeInfo()} for startup diagnostics and crash logs.
 *
 * @param version           WasmCore library version (from JAR manifest or {@code "dev"})
 * @param os                normalized operating system name ({@code windows}, {@code linux}, {@code macos})
 * @param arch              normalized CPU architecture ({@code x86_64}, {@code aarch64})
 * @param wasmtimeVersion   embedded Wasmtime crate version
 * @param nativeLibraryPath absolute path to the extracted native runtime library
 */
public record WasmRuntimeInfo(
        String version,
        String os,
        String arch,
        String wasmtimeVersion,
        Path nativeLibraryPath) {
}
