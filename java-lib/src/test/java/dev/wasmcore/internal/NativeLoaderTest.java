package dev.wasmcore.internal;

import org.junit.jupiter.api.Test;

import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Unit tests for {@link NativeLoader}'s OS/architecture normalization and resource
 * resolution, plus a smoke test that the native runtime bundled in this build's
 * resources can actually be extracted and loaded.
 */
class NativeLoaderTest {

    // ------------------------------------------------------------------
    // OS normalization
    // ------------------------------------------------------------------

    @Test
    void normalizesSupportedOperatingSystems() {
        assertEquals("windows", NativeLoader.normalizeOs("Windows 11"));
        assertEquals("windows", NativeLoader.normalizeOs("Windows 10"));
        assertEquals("windows", NativeLoader.normalizeOs("WINDOWS SERVER 2022"));
        assertEquals("linux", NativeLoader.normalizeOs("Linux"));
        assertEquals("linux", NativeLoader.normalizeOs("LINUX"));
        assertEquals("macos", NativeLoader.normalizeOs("Mac OS X"));
        assertEquals("macos", NativeLoader.normalizeOs("macOS"));
        // "Darwin" contains "win"; it must still be classified as macOS.
        assertEquals("macos", NativeLoader.normalizeOs("Darwin"));
        assertEquals("macos", NativeLoader.normalizeOs("darwin"));
    }

    @Test
    void rejectsUnsupportedOperatingSystems() {
        UnsupportedOperationException error = assertThrows(UnsupportedOperationException.class,
                () -> NativeLoader.normalizeOs("Plan 9"));
        assertTrue(error.getMessage().contains("Plan 9"), error.getMessage());

        assertThrows(UnsupportedOperationException.class, () -> NativeLoader.normalizeOs("FreeBSD"));
        assertThrows(UnsupportedOperationException.class, () -> NativeLoader.normalizeOs(""));
        assertThrows(UnsupportedOperationException.class, () -> NativeLoader.normalizeOs(null));
    }

    // ------------------------------------------------------------------
    // Architecture normalization
    // ------------------------------------------------------------------

    @Test
    void normalizesSupportedArchitectures() {
        assertEquals("x86_64", NativeLoader.normalizeArch("amd64"));
        assertEquals("x86_64", NativeLoader.normalizeArch("AMD64"));
        assertEquals("x86_64", NativeLoader.normalizeArch("x86_64"));
        assertEquals("x86_64", NativeLoader.normalizeArch("x64"));
        assertEquals("aarch64", NativeLoader.normalizeArch("aarch64"));
        assertEquals("aarch64", NativeLoader.normalizeArch("AARCH64"));
        assertEquals("aarch64", NativeLoader.normalizeArch("arm64"));
    }

    @Test
    void rejectsUnsupportedArchitectures() {
        UnsupportedOperationException error = assertThrows(UnsupportedOperationException.class,
                () -> NativeLoader.normalizeArch("mips"));
        assertTrue(error.getMessage().contains("mips"), error.getMessage());

        assertThrows(UnsupportedOperationException.class, () -> NativeLoader.normalizeArch("x86"));
        assertThrows(UnsupportedOperationException.class, () -> NativeLoader.normalizeArch(""));
        assertThrows(UnsupportedOperationException.class, () -> NativeLoader.normalizeArch(null));
    }

    // ------------------------------------------------------------------
    // Target resolution: /natives/<os>-<arch>/<libName>
    // ------------------------------------------------------------------

    @Test
    void resolvesTheExactResourcePathForEverySupportedPlatform() {
        assertTarget("Windows 11", "amd64",
                "windows", "x86_64", "windows-x86_64",
                "mc_wasm_runtime.dll", "/natives/windows-x86_64/mc_wasm_runtime.dll");
        assertTarget("Linux", "amd64",
                "linux", "x86_64", "linux-x86_64",
                "libmc_wasm_runtime.so", "/natives/linux-x86_64/libmc_wasm_runtime.so");
        assertTarget("Linux", "aarch64",
                "linux", "aarch64", "linux-aarch64",
                "libmc_wasm_runtime.so", "/natives/linux-aarch64/libmc_wasm_runtime.so");
        assertTarget("Mac OS X", "x86_64",
                "macos", "x86_64", "macos-x86_64",
                "libmc_wasm_runtime.dylib", "/natives/macos-x86_64/libmc_wasm_runtime.dylib");
        assertTarget("Mac OS X", "arm64",
                "macos", "aarch64", "macos-aarch64",
                "libmc_wasm_runtime.dylib", "/natives/macos-aarch64/libmc_wasm_runtime.dylib");
    }

    private static void assertTarget(String osProperty, String archProperty,
                                     String expectedOs, String expectedArch, String expectedPlatform,
                                     String expectedLib, String expectedResource) {
        NativeLoader.NativeTarget target = NativeLoader.resolveTarget(osProperty, archProperty);
        assertEquals(expectedOs, target.os(), "os");
        assertEquals(expectedArch, target.arch(), "arch");
        assertEquals(expectedPlatform, target.platform(), "platform");
        assertEquals(expectedLib, target.libraryFileName(), "library file name");
        assertEquals(expectedResource, target.resourcePath(), "resource path");
    }

    @Test
    void rejectsPlatformsWithoutABundledNativeRuntime() {
        // Windows on ARM is not one of the five packaged targets.
        UnsupportedOperationException windowsArm = assertThrows(UnsupportedOperationException.class,
                () -> NativeLoader.resolveTarget("Windows 11", "aarch64"));
        assertTrue(windowsArm.getMessage().contains("Windows 11"), windowsArm.getMessage());
        assertTrue(windowsArm.getMessage().contains("aarch64"), windowsArm.getMessage());
        assertTrue(windowsArm.getMessage().contains("windows-aarch64"), windowsArm.getMessage());

        // Unknown OS / arch combinations still report both detected values.
        UnsupportedOperationException freeBsd = assertThrows(UnsupportedOperationException.class,
                () -> NativeLoader.resolveTarget("FreeBSD", "amd64"));
        assertTrue(freeBsd.getMessage().contains("FreeBSD"), freeBsd.getMessage());
        assertTrue(freeBsd.getMessage().contains("amd64"), freeBsd.getMessage());

        UnsupportedOperationException mips = assertThrows(UnsupportedOperationException.class,
                () -> NativeLoader.resolveTarget("Linux", "mips"));
        assertTrue(mips.getMessage().contains("Linux"), mips.getMessage());
        assertTrue(mips.getMessage().contains("mips"), mips.getMessage());
    }

    @Test
    void mapsLibraryFileNamesPerOperatingSystem() {
        assertEquals("mc_wasm_runtime.dll", NativeLoader.libraryFileName("windows"));
        assertEquals("libmc_wasm_runtime.so", NativeLoader.libraryFileName("linux"));
        assertEquals("libmc_wasm_runtime.dylib", NativeLoader.libraryFileName("macos"));
        assertThrows(UnsupportedOperationException.class, () -> NativeLoader.libraryFileName("solaris"));
    }

    @Test
    void listsAllFiveSupportedPlatforms() {
        assertEquals(
                "linux-aarch64, linux-x86_64, macos-aarch64, macos-x86_64, windows-x86_64",
                NativeLoader.supportedPlatformsList());
    }

    @Test
    void missingBundledNativeResourceIsReportedWithDetectedOsAndArch() {
        // A supported platform whose resource is simply absent from the class path (as in
        // a dev-mode JAR built on another OS) must fail clearly, naming OS, arch and path.
        NativeLoader.NativeTarget target = NativeLoader.resolveTarget("Mac OS X", "arm64");
        ClassLoader withoutNatives = new ClassLoader(null) {
            // Parent is the bootstrap loader, so no application resources are visible.
        };

        UnsupportedOperationException error = assertThrows(UnsupportedOperationException.class,
                () -> NativeLoader.extract(target, withoutNatives));
        assertTrue(error.getMessage().contains("macos"), error.getMessage());
        assertTrue(error.getMessage().contains("aarch64"), error.getMessage());
        assertTrue(error.getMessage().contains("/natives/macos-aarch64/libmc_wasm_runtime.dylib"),
                error.getMessage());
    }

    // ------------------------------------------------------------------
    // Bundled native runtime
    // ------------------------------------------------------------------

    @Test
    void loadsBundledNativeRuntimeExactlyOnce() {
        NativeLoader.ensureLoaded();
        assertTrue(NativeLoader.isLoaded());

        // Repeated calls are no-ops once the library has been loaded.
        NativeLoader.ensureLoaded();
        NativeLoader.ensureLoaded();
        assertTrue(NativeLoader.isLoaded());
    }

    @Test
    void concurrentExtractionReusesContentHashedTargetWithoutConflicts() throws Exception {
        byte[] fakeLib = "wasmcore-concurrent-extraction-test-payload".getBytes(java.nio.charset.StandardCharsets.UTF_8);
        NativeLoader.NativeTarget target = NativeLoader.resolveTarget("Windows 11", "amd64");
        String expectedResource = target.resourcePath().substring(1);
        ClassLoader loader = new ClassLoader(null) {
            @Override
            public InputStream getResourceAsStream(String name) {
                return expectedResource.equals(name) ? new ByteArrayInputStream(fakeLib) : null;
            }
        };

        List<Callable<Path>> tasks = new ArrayList<>();
        for (int i = 0; i < 8; i++) {
            tasks.add(() -> NativeLoader.extract(target, loader));
        }

        try (ExecutorService pool = Executors.newFixedThreadPool(8)) {
            List<Future<Path>> futures = pool.invokeAll(tasks);
            Path first = futures.get(0).get();
            assertTrue(Files.isRegularFile(first));
            assertArrayEquals(fakeLib, Files.readAllBytes(first));
            for (Future<Path> future : futures) {
                assertEquals(first, future.get(), "concurrent extractions should reuse the hashed target");
            }
            Files.deleteIfExists(first);
            Files.deleteIfExists(first.getParent());
        }
    }
}
