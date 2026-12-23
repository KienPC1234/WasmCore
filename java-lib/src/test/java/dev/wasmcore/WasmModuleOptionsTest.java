package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.nio.file.Path;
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
    void defaultsAreImmutableAndUseTheDefaultFuelBudget() {
        WasmModuleOptions defaults = WasmModuleOptions.defaults();

        assertSame(defaults, WasmModuleOptions.defaults());
        assertEquals(WasmModuleOptions.DEFAULT_FUEL_LIMIT, defaults.fuelLimit());
        assertEquals(10_000_000L, WasmModuleOptions.DEFAULT_FUEL_LIMIT);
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
    void withHostFunctionAccumulatesBindingsWithoutMutatingTheOriginal() {
        WasmHostFunction add = (a, b) -> a + b;
        WasmHostFunction mul = (a, b) -> a * b;

        WasmModuleOptions first = WasmModuleOptions.defaults()
                .withFuelLimit(777)
                .withHostFunction("env", "host_add", add);
        WasmModuleOptions second = first.withHostFunction(HostFunctionBinding.of("env", "host_mul", mul));

        assertTrue(WasmModuleOptions.defaults().hostFunctions().isEmpty());
        assertEquals(1, first.hostFunctions().size());
        assertEquals(2, second.hostFunctions().size());

        // Chained options keep earlier settings.
        assertEquals(777, second.fuelLimit());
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
        assertThrows(NullPointerException.class, () -> WasmCore.loadModule(null));
        assertThrows(NullPointerException.class,
                () -> WasmCore.loadModule(Path.of("whatever.wasm"), (WasmModuleOptions) null));
    }

    @Test
    void optionsToStringMentionsTheFuelLimitAndBindings() {
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withFuelLimit(42)
                .withHostFunction("env", "host_add", (a, b) -> a + b);

        String text = options.toString();
        assertTrue(text.contains("fuelLimit=42"), text);
        assertTrue(text.contains("host_add"), text);
        assertEquals(List.of("env"), options.hostFunctions().stream().map(HostFunctionBinding::module).toList());
    }
}
