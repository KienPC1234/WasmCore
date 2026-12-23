package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.nio.file.Path;
import java.time.Duration;
import java.util.List;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Pure-Java unit tests for {@link WasmModuleOptions}, {@link HostFunctionBinding} and
 * argument validation in {@link WasmCore} that runs before any native code.
 */
class WasmModuleOptionsTest {

    @Test
    void defaultsAreImmutableAndUseTheDefaultLimits() {
        WasmModuleOptions defaults = WasmModuleOptions.defaults();

        assertSame(defaults, WasmModuleOptions.defaults());
        assertEquals(WasmModuleOptions.DEFAULT_FUEL_LIMIT, defaults.fuelLimit());
        assertEquals(10_000_000L, WasmModuleOptions.DEFAULT_FUEL_LIMIT);
        assertEquals(WasmModuleOptions.DEFAULT_MEMORY_LIMIT_BYTES, defaults.memoryLimitBytes());
        assertEquals(256L * 1024 * 1024, WasmModuleOptions.DEFAULT_MEMORY_LIMIT_BYTES);
        assertEquals(WasmModuleOptions.NO_TIMEOUT, defaults.timeoutMillis());
        assertEquals(0L, defaults.timeoutMillis(), "no wall-clock timeout by default");
        assertEquals(4L * 1024 * 1024 * 1024, WasmModuleOptions.MAX_MEMORY_LIMIT_BYTES);
        assertEquals(WasmModuleOptions.DEFAULT_MAX_MODULE_BYTES, defaults.maxModuleBytes());
        assertEquals(64L * 1024 * 1024, WasmModuleOptions.DEFAULT_MAX_MODULE_BYTES);
        assertTrue(defaults.hostFunctions().isEmpty());
        assertThrows(UnsupportedOperationException.class,
                () -> defaults.hostFunctions().add(HostFunctionBinding.of("env", "x", (a, b) -> a)));
    }

    @Test
    void withFuelLimitReturnsANewValidatedCopy() {
        WasmModuleOptions defaults = WasmModuleOptions.defaults();
        WasmModuleOptions small = defaults.withFuelLimit(1_234);

        assertNotSame(defaults, small);
        assertEquals(1_234, small.fuelLimit());
        assertEquals(WasmModuleOptions.DEFAULT_FUEL_LIMIT, defaults.fuelLimit(),
                "the original options must not be modified");
        assertThrows(IllegalArgumentException.class, () -> defaults.withFuelLimit(0));
        assertThrows(IllegalArgumentException.class, () -> defaults.withFuelLimit(-1));
    }

    @Test
    void withMemoryLimitBytesReturnsANewValidatedCopy() {
        WasmModuleOptions defaults = WasmModuleOptions.defaults();

        WasmModuleOptions tiny = defaults.withMemoryLimitBytes(64L * 1024);
        assertEquals(64L * 1024, tiny.memoryLimitBytes());
        assertEquals(WasmModuleOptions.DEFAULT_MEMORY_LIMIT_BYTES, defaults.memoryLimitBytes());
        assertEquals(WasmModuleOptions.DEFAULT_FUEL_LIMIT, tiny.fuelLimit(), "other settings are kept");

        assertEquals(1L, defaults.withMemoryLimitBytes(1L).memoryLimitBytes());
        assertEquals(WasmModuleOptions.MAX_MEMORY_LIMIT_BYTES,
                defaults.withMemoryLimitBytes(WasmModuleOptions.MAX_MEMORY_LIMIT_BYTES).memoryLimitBytes());

        assertThrows(IllegalArgumentException.class, () -> defaults.withMemoryLimitBytes(0));
        assertThrows(IllegalArgumentException.class, () -> defaults.withMemoryLimitBytes(-1));
        assertThrows(IllegalArgumentException.class,
                () -> defaults.withMemoryLimitBytes(WasmModuleOptions.MAX_MEMORY_LIMIT_BYTES + 1));
    }

    @Test
    void withMaxModuleBytesReturnsANewValidatedCopy() {
        WasmModuleOptions defaults = WasmModuleOptions.defaults();

        WasmModuleOptions capped = defaults.withMaxModuleBytes(1024);
        assertEquals(1024, capped.maxModuleBytes());
        assertEquals(WasmModuleOptions.DEFAULT_MAX_MODULE_BYTES, defaults.maxModuleBytes(),
                "the original options are unchanged");
        assertEquals(WasmModuleOptions.DEFAULT_FUEL_LIMIT, capped.fuelLimit(), "other settings are kept");
        assertEquals(1, defaults.withMaxModuleBytes(1).maxModuleBytes());

        assertThrows(IllegalArgumentException.class, () -> defaults.withMaxModuleBytes(0));
        assertThrows(IllegalArgumentException.class, () -> defaults.withMaxModuleBytes(-1));
    }

    @Test
    void withTimeoutConvertsToMillisecondsAndValidates() {
        WasmModuleOptions defaults = WasmModuleOptions.defaults();

        WasmModuleOptions timed = defaults.withTimeout(Duration.ofMillis(250));
        assertEquals(250, timed.timeoutMillis());
        assertEquals(WasmModuleOptions.NO_TIMEOUT, defaults.timeoutMillis(), "the original options are unchanged");

        // Sub-millisecond timeouts round up to 1 ms; longer ones convert exactly.
        assertEquals(1, defaults.withTimeout(Duration.ofNanos(1)).timeoutMillis());
        assertEquals(2_000, defaults.withTimeout(Duration.ofSeconds(2)).timeoutMillis());
        assertEquals(1, defaults.withTimeoutMillis(1).timeoutMillis());

        // withTimeoutMillis(0) disables a previously configured timeout.
        assertEquals(WasmModuleOptions.NO_TIMEOUT, timed.withTimeoutMillis(0).timeoutMillis());
        // Defaults stay untouched and timed options can be derived without losing the timeout.
        assertEquals(250, timed.withFuelLimit(5_000).timeoutMillis());

        assertThrows(NullPointerException.class, () -> defaults.withTimeout(null));
        assertThrows(IllegalArgumentException.class, () -> defaults.withTimeout(Duration.ZERO));
        assertThrows(IllegalArgumentException.class, () -> defaults.withTimeout(Duration.ofMillis(-5)));
        assertThrows(IllegalArgumentException.class, () -> defaults.withTimeoutMillis(-1));
    }

    @Test
    void withHostFunctionAccumulatesBindingsWithoutMutatingTheOriginal() {
        WasmHostFunction add = (a, b) -> a + b;
        WasmHostFunction mul = (a, b) -> a * b;

        WasmModuleOptions first = WasmModuleOptions.defaults()
                .withFuelLimit(777)
                .withMemoryLimitBytes(1024L * 1024)
                .withTimeout(Duration.ofMillis(300))
                .withMaxModuleBytes(4096)
                .withHostFunction("env", "host_add", add);
        WasmModuleOptions second = first.withHostFunction(HostFunctionBinding.of("env", "host_mul", mul));

        assertTrue(WasmModuleOptions.defaults().hostFunctions().isEmpty());
        assertEquals(1, first.hostFunctions().size());
        assertEquals(2, second.hostFunctions().size());

        // Chained options keep earlier settings.
        assertEquals(777, second.fuelLimit());
        assertEquals(1024L * 1024, second.memoryLimitBytes());
        assertEquals(300, second.timeoutMillis());
        assertEquals(4096, second.maxModuleBytes());
        assertEquals("env", second.hostFunctions().get(0).module());
        assertEquals("host_add", second.hostFunctions().get(0).name());
        assertSame(add, second.hostFunctions().get(0).function());
        assertEquals("env", second.hostFunctions().get(1).module());
        assertEquals("host_mul", second.hostFunctions().get(1).name());
        assertSame(mul, second.hostFunctions().get(1).function());
        assertThrows(UnsupportedOperationException.class,
                () -> second.hostFunctions().clear());
    }

    @Test
    void bindingsAndArgumentsAreValidated() {
        WasmHostFunction function = (a, b) -> a;

        assertThrows(NullPointerException.class, () -> HostFunctionBinding.of(null, "x", function));
        assertThrows(NullPointerException.class, () -> HostFunctionBinding.of("env", null, function));
        assertThrows(NullPointerException.class, () -> HostFunctionBinding.of("env", "x", null));
        assertThrows(IllegalArgumentException.class, () -> HostFunctionBinding.of("", "x", function));
        assertThrows(IllegalArgumentException.class, () -> HostFunctionBinding.of("env", "", function));

        assertThrows(NullPointerException.class,
                () -> WasmModuleOptions.defaults().withHostFunction((HostFunctionBinding) null));
        assertThrows(NullPointerException.class,
                () -> WasmModuleOptions.defaults().withHostFunction("env", null, function));
        assertThrows(NullPointerException.class,
                () -> WasmModuleOptions.defaults().withHostFunction("env", "x", null));
    }

    @Test
    void loadModuleRejectsNullArgumentsBeforeTouchingNativeCode() {
        assertThrows(NullPointerException.class, () -> WasmCore.loadModule((Path) null));
        assertThrows(NullPointerException.class, () -> WasmCore.loadModule((byte[]) null));
        assertThrows(NullPointerException.class,
                () -> WasmCore.loadModule(Path.of("whatever.wasm"), (WasmModuleOptions) null));
        assertThrows(NullPointerException.class,
                () -> WasmCore.loadModule(new byte[]{0}, (WasmModuleOptions) null));
        assertThrows(NullPointerException.class, () -> WasmCore.compileModule((byte[]) null));
        assertThrows(NullPointerException.class, () -> WasmCore.compileModule((Path) null));
        assertThrows(NullPointerException.class, () -> WasmCore.compileModule(new byte[]{0}, (WasmModuleOptions) null));
    }

    @Test
    void optionsToStringMentionsAllSettings() {
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withFuelLimit(42)
                .withMemoryLimitBytes(2048)
                .withTimeoutMillis(99)
                .withMaxModuleBytes(4096)
                .withHostFunction("env", "host_add", (a, b) -> a + b);

        String text = options.toString();
        assertTrue(text.contains("fuelLimit=42"), text);
        assertTrue(text.contains("memoryLimitBytes=2048"), text);
        assertTrue(text.contains("timeoutMillis=99"), text);
        assertTrue(text.contains("maxModuleBytes=4096"), text);
        assertTrue(text.contains("host_add"), text);
        assertEquals(List.of("env"), options.hostFunctions().stream().map(HostFunctionBinding::module).toList());
    }
}
