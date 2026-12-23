package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.nio.file.Path;
import java.util.List;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WasiIntegrationTest {

    private static Path wasiModulePath() {
        String configured = System.getProperty("wasmcore.test.wasi");
        if (configured == null || configured.isBlank()) {
            throw new IllegalStateException("System property wasmcore.test.wasi is not set");
        }
        return Path.of(configured);
    }

    @Test
    void wasiIsDisabledByDefault() {
        assertThrows(WasmLoadException.class, () -> WasmCore.loadModule(wasiModulePath()));
    }

    @Test
    void runsStdPrintlnHashMapClockArgsEnvAndDeniesFilesystem() {
        WasiOptions wasi = WasiOptions.defaults()
                .withArgs(List.of("guest.wasm", "--flag"))
                .withEnv(Map.of("WASMCORE_MODE", "sandboxed"))
                .withCaptureOutput(true);
        WasmModuleOptions options = WasmModuleOptions.defaults().withWasi(wasi);

        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), options)) {
            module.callVoid("_start");

            String stdout = module.drainStdoutUtf8();
            String stderr = module.drainStderrUtf8();

            assertTrue(stdout.contains("args=guest.wasm,--flag"), stdout);
            assertTrue(stdout.contains("env=sandboxed"), stdout);
            assertTrue(stdout.contains("map_sum=3"), stdout);
            assertTrue(stdout.contains("realtime_positive=true"), stdout);
            assertTrue(stdout.contains("monotonic_ok=true"), stdout);
            assertTrue(stdout.contains("fs_denied=true"), stdout);
            assertTrue(stderr.contains("stderr_ok=true"), stderr);

            // Draining clears the buffer.
            assertEquals("", module.drainStdoutUtf8());
            assertEquals("", module.drainStderrUtf8());
        }
    }

    @Test
    void stdoutCaptureIsDisabledByDefaultAndCappedWhenEnabled() {
        WasmModuleOptions discardOptions = WasmModuleOptions.defaults()
                .withWasi(WasiOptions.defaults().withArg("guest.wasm"));
        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), discardOptions)) {
            module.callVoid("_start");
            assertEquals("", module.drainStdoutUtf8());
            assertEquals("", module.drainStderrUtf8());
        }

        WasmModuleOptions cappedOptions = WasmModuleOptions.defaults()
                .withWasi(WasiOptions.defaults()
                        .withCaptureOutput(true)
                        .withMaxOutputBytes(16));
        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), cappedOptions)) {
            module.callVoid("_start");
            assertEquals(16, module.drainStdout().length);
        }
    }

    @Test
    void procExitThrowsWasmExitExceptionWithoutTerminatingJvm() {
        WasiOptions wasi = WasiOptions.defaults()
                .withEnv("WASMCORE_EXIT_CODE", "42")
                .withCaptureOutput(true);
        WasmModuleOptions options = WasmModuleOptions.defaults().withWasi(wasi);

        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), options)) {
            WasmExitException exit = assertThrows(
                    WasmExitException.class,
                    () -> module.callVoid("_start"));
            assertEquals(42, exit.exitCode());
            assertEquals(WasmTrapException.TrapKind.EXIT, exit.kind());
            assertEquals("_start", exit.functionName());
            assertTrue(module.drainStdoutUtf8().contains("map_sum=3"));
        }
    }

    @Test
    void allowClockAndAllowRandomCanBeDisabled() {
        WasmModuleOptions noClock = WasmModuleOptions.defaults()
                .withWasi(WasiOptions.defaults()
                        .withCaptureOutput(true)
                        .withAllowClock(false));
        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), noClock)) {
            assertThrows(WasmTrapException.class, () -> module.callVoid("_start"));
        }

        WasmModuleOptions noRandom = WasmModuleOptions.defaults()
                .withWasi(WasiOptions.defaults()
                        .withCaptureOutput(true)
                        .withAllowRandom(false));
        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), noRandom)) {
            // Rust std HashMap falls back or panics when random_get fails; either way
            // the guest call must not silently succeed with a hardcoded seed.
            assertThrows(WasmTrapException.class, () -> module.callVoid("_start"));
        }
    }

    @Test
    void hotReloadReappliesWasiOptionsAndResetsOutputBuffers() {
        WasiOptions wasi = WasiOptions.defaults()
                .withArgs(List.of("reloaded.wasm"))
                .withEnv("WASMCORE_MODE", "after-reload")
                .withCaptureOutput(true);
        WasmModuleOptions options = WasmModuleOptions.defaults().withWasi(wasi);

        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), options)) {
            // Leave stdout unread from the first instance; reload must start with fresh buffers.
            module.callVoid("_start");
            assertTrue(module.hotReload());
            assertEquals("", module.drainStdoutUtf8());

            // Calling _start works again on the freshly reloaded instance.
            module.callVoid("_start");
            String stdout = module.drainStdoutUtf8();
            assertTrue(stdout.contains("args=reloaded.wasm"), stdout);
            assertTrue(stdout.contains("env=after-reload"), stdout);
        }
    }

    @Test
    void compiledModuleIsolatesWasiOutputPerInstance() {
        try (CompiledModule compiled = WasmCore.compileModule(wasiModulePath())) {
            WasmModuleOptions firstOptions = WasmModuleOptions.defaults()
                    .withWasi(WasiOptions.defaults()
                            .withEnv("WASMCORE_MODE", "instance-one")
                            .withCaptureOutput(true));
            WasmModuleOptions secondOptions = WasmModuleOptions.defaults()
                    .withWasi(WasiOptions.defaults()
                            .withEnv("WASMCORE_MODE", "instance-two")
                            .withCaptureOutput(true));

            try (WasmModule first = compiled.newInstance(firstOptions);
                 WasmModule second = compiled.newInstance(secondOptions)) {
                first.callVoid("_start");
                second.callVoid("_start");

                assertTrue(first.drainStdoutUtf8().contains("env=instance-one"));
                assertTrue(second.drainStdoutUtf8().contains("env=instance-two"));
            }
        }
    }

    @Test
    void wasiOptionsValidation() {
        assertThrows(IllegalArgumentException.class, () -> WasiOptions.defaults().withMaxOutputBytes(-1));
        assertThrows(IllegalArgumentException.class, () -> WasiOptions.defaults().withEnv("", "v"));
        assertThrows(IllegalArgumentException.class, () -> WasiOptions.defaults().withEnv("A=B", "v"));
        assertThrows(NullPointerException.class, () -> WasmModuleOptions.defaults().withWasi(null));
    }
}
