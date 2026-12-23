package dev.wasmcore.internal;

import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.Locale;
import java.util.Set;
import java.util.TreeSet;

/**
 * Extracts and loads the WasmCore native runtime bundled in the JAR.
 *
 * <p>Native libraries live at a fixed resource path per platform:
 * <pre>
 * /natives/windows-x86_64/mc_wasm_runtime.dll
 * /natives/linux-x86_64/libmc_wasm_runtime.so
 * /natives/linux-aarch64/libmc_wasm_runtime.so
 * /natives/macos-x86_64/libmc_wasm_runtime.dylib
 * /natives/macos-aarch64/libmc_wasm_runtime.dylib
 * </pre>
 *
 * <p>On first use the matching library is copied to a private temporary directory
 * (marked for deletion on JVM exit), loaded with {@link System#load(String)}, and the
 * result is cached for the lifetime of the class loader. Initialization is guarded by
 * a lock so concurrent first calls load the library exactly once; if loading fails,
 * the next call retries.
 *
 * <p>If the detected OS/architecture is not supported, or the JAR does not contain the
 * resource for it, {@link #ensureLoaded()} throws {@link UnsupportedOperationException}
 * naming the detected {@code os.name} and {@code os.arch} values.
 */
public final class NativeLoader {

    /** Base file name of the native runtime, without platform prefix or extension. */
    public static final String LIBRARY_BASE_NAME = "mc_wasm_runtime";

    /** Classpath root (absolute, JAR-relative) holding the per-platform libraries. */
    static final String RESOURCE_ROOT = "/natives/";

    /** Every platform for which WasmCore ships a native runtime. */
    static final Set<String> SUPPORTED_PLATFORMS = Set.of(
            "windows-x86_64",
            "linux-x86_64",
            "linux-aarch64",
            "macos-x86_64",
            "macos-aarch64");

    private static final Object LOCK = new Object();

    /** Set to {@code true} only after {@link System#load(String)} has succeeded. */
    private static volatile boolean loaded;

    private NativeLoader() {
    }

    /**
     * The normalized platform and the exact JAR resource selected for it.
     *
     * @param os              normalized OS: {@code windows}, {@code linux} or {@code macos}
     * @param arch            normalized architecture: {@code x86_64} or {@code aarch64}
     * @param platform        {@code <os>-<arch>}
     * @param libraryFileName file name of the native library for {@code os}
     * @param resourcePath    absolute JAR path {@code /natives/<os>-<arch>/<libraryFileName>}
     */
    record NativeTarget(String os, String arch, String platform, String libraryFileName, String resourcePath) {
    }

    /**
     * Ensures the native runtime for the current OS and architecture is loaded.
     *
     * <p>Thread-safe and idempotent. Blocks other callers while the first extraction
     * and load are in progress.
     *
     * @throws UnsupportedOperationException if the platform is unsupported or this JAR
     *                                       contains no native runtime for it; the message
     *                                       names the detected OS and architecture
     * @throws UnsatisfiedLinkError          if the operating system rejects the extracted library
     */
    public static void ensureLoaded() {
        if (loaded) {
            return;
        }
        synchronized (LOCK) {
            if (loaded) {
                return;
            }
            NativeTarget target = resolveTarget(
                    System.getProperty("os.name", ""),
                    System.getProperty("os.arch", ""));
            Path extracted = extract(target);
            try {
                System.load(extracted.toAbsolutePath().toString());
            } catch (UnsatisfiedLinkError | SecurityException e) {
                UnsatisfiedLinkError error = new UnsatisfiedLinkError(
                        "WasmCore: failed to load native library " + extracted
                                + " (os=" + target.os() + ", arch=" + target.arch() + "): " + e.getMessage());
                error.initCause(e);
                throw error;
            }
            loaded = true;
        }
    }

    /**
     * Returns whether the native runtime has been loaded in this class loader.
     *
     * @return {@code true} once {@link #ensureLoaded()} has completed successfully
     */
    public static boolean isLoaded() {
        return loaded;
    }

    /**
     * Normalizes a value of the {@code os.name} system property to {@code windows},
     * {@code linux} or {@code macos}.
     *
     * @throws UnsupportedOperationException for any other operating system
     */
    static String normalizeOs(String osName) {
        String normalized = osName == null ? "" : osName.toLowerCase(Locale.ROOT);
        // "darwin" contains "win", so macOS must be checked before Windows.
        if (normalized.contains("mac") || normalized.contains("darwin") || normalized.contains("osx")) {
            return "macos";
        }
        if (normalized.contains("win")) {
            return "windows";
        }
        if (normalized.contains("linux") || normalized.contains("nux")) {
            return "linux";
        }
        throw new UnsupportedOperationException("unsupported operating system '" + osName
                + "' (expected one of: windows, linux, macos)");
    }

    /**
     * Normalizes a value of the {@code os.arch} system property: {@code amd64} and
     * {@code x86_64} become {@code x86_64}; {@code aarch64} and {@code arm64} become
     * {@code aarch64}.
     *
     * @throws UnsupportedOperationException for any other architecture
     */
    static String normalizeArch(String archName) {
        String normalized = archName == null ? "" : archName.toLowerCase(Locale.ROOT);
        return switch (normalized) {
            case "amd64", "x86_64", "x64" -> "x86_64";
            case "aarch64", "arm64" -> "aarch64";
            default -> throw new UnsupportedOperationException("unsupported CPU architecture '" + archName
                    + "' (expected one of: amd64, x86_64, aarch64, arm64)");
        };
    }

    /**
     * Resolves the exact native library resource for the given {@code os.name} and
     * {@code os.arch} property values.
     *
     * @throws UnsupportedOperationException if the OS or architecture is not recognized,
     *                                       or the combination has no bundled native runtime;
     *                                       the message includes both detected values
     */
    static NativeTarget resolveTarget(String osProperty, String archProperty) {
        String os;
        String arch;
        try {
            os = normalizeOs(osProperty);
            arch = normalizeArch(archProperty);
        } catch (UnsupportedOperationException e) {
            throw new UnsupportedOperationException("WasmCore: unsupported platform (detected os.name='"
                    + osProperty + "', os.arch='" + archProperty + "'): " + e.getMessage(), e);
        }
        String platform = os + "-" + arch;
        if (!SUPPORTED_PLATFORMS.contains(platform)) {
            throw new UnsupportedOperationException("WasmCore: unsupported platform (detected os.name='"
                    + osProperty + "', os.arch='" + archProperty + "' -> " + platform
                    + "). Supported platforms: " + supportedPlatformsList());
        }
        String libFileName = libraryFileName(os);
        String resourcePath = RESOURCE_ROOT + platform + "/" + libFileName;
        return new NativeTarget(os, arch, platform, libFileName, resourcePath);
    }

    /**
     * Returns the platform-specific library file name for a normalized OS.
     *
     * @param normalizedOs one of {@code windows}, {@code linux}, {@code macos}
     */
    static String libraryFileName(String normalizedOs) {
        return switch (normalizedOs) {
            case "windows" -> LIBRARY_BASE_NAME + ".dll";
            case "linux" -> "lib" + LIBRARY_BASE_NAME + ".so";
            case "macos" -> "lib" + LIBRARY_BASE_NAME + ".dylib";
            default -> throw new UnsupportedOperationException(
                    "unsupported operating system '" + normalizedOs + "' (expected one of: windows, linux, macos)");
        };
    }

    /** Sorted, human-readable list of supported platforms for error messages. */
    static String supportedPlatformsList() {
        return String.join(", ", new TreeSet<>(SUPPORTED_PLATFORMS));
    }

    /**
     * Copies the native library for {@code target} from this class loader's resources
     * into a private temporary directory and returns the extracted path.
     */
    private static Path extract(NativeTarget target) {
        return extract(target, NativeLoader.class.getClassLoader());
    }

    /**
     * Copies the native library for {@code target} from {@code classLoader} into a
     * private temporary directory and returns the extracted path. Both the file and its
     * directory are scheduled for deletion when the JVM exits.
     *
     * @throws UnsupportedOperationException if {@code classLoader} has no resource at
     *                                       {@code target.resourcePath()}; the message
     *                                       names the normalized OS and architecture
     */
    static Path extract(NativeTarget target, ClassLoader classLoader) {
        // ClassLoader resource names are relative to the class path root (no leading slash).
        String resource = target.resourcePath().substring(1);
        try (InputStream in = classLoader.getResourceAsStream(resource)) {
            if (in == null) {
                throw new UnsupportedOperationException("WasmCore: no native runtime is bundled for the detected platform"
                        + " os=" + target.os() + ", arch=" + target.arch()
                        + " (expected resource " + target.resourcePath() + " inside the JAR)");
            }
            Path tempDir = Files.createTempDirectory("wasmcore-natives-");
            // deleteOnExit removes entries in reverse registration order, so the
            // directory (registered first) is removed after the library file inside it.
            tempDir.toFile().deleteOnExit();
            Path out = tempDir.resolve(target.libraryFileName());
            out.toFile().deleteOnExit();
            Files.copy(in, out, StandardCopyOption.REPLACE_EXISTING);
            return out;
        } catch (IOException e) {
            throw new IllegalStateException("WasmCore: failed to extract native library " + target.resourcePath()
                    + " (os=" + target.os() + ", arch=" + target.arch() + "): " + e.getMessage(), e);
        }
    }
}
