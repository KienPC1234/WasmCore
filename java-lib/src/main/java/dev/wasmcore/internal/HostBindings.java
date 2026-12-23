package dev.wasmcore.internal;

import dev.wasmcore.HostFunctionBinding;

import java.util.List;
import java.util.Objects;

/**
 * Flattens {@link HostFunctionBinding}s into the parallel arrays expected by
 * {@link NativeBindings}. Internal API.
 */
public final class HostBindings {

    private static final HostBindings EMPTY =
            new HostBindings(new String[0], new String[0], new int[0], new Object[0]);

    private final String[] modules;
    private final String[] names;
    private final int[] kinds;
    private final Object[] callbacks;

    private HostBindings(String[] modules, String[] names, int[] kinds, Object[] callbacks) {
        this.modules = modules;
        this.names = names;
        this.kinds = kinds;
        this.callbacks = callbacks;
    }

    /**
     * Returns the shared empty binding set.
     *
     * @return empty bindings
     */
    public static HostBindings empty() {
        return EMPTY;
    }

    /**
     * Flattens a list of bindings into parallel {@code modules}, {@code names},
     * {@code kinds} and {@code callbacks} arrays.
     *
     * @param bindings bindings to flatten
     * @return flattened bindings
     * @throws NullPointerException if the list or one of its elements is {@code null}
     */
    public static HostBindings of(List<HostFunctionBinding> bindings) {
        Objects.requireNonNull(bindings, "bindings");
        if (bindings.isEmpty()) {
            return EMPTY;
        }
        int size = bindings.size();
        String[] modules = new String[size];
        String[] names = new String[size];
        int[] kinds = new int[size];
        Object[] callbacks = new Object[size];
        for (int i = 0; i < size; i++) {
            HostFunctionBinding binding =
                    Objects.requireNonNull(bindings.get(i), "bindings[" + i + "]");
            modules[i] = binding.module();
            names[i] = binding.name();
            kinds[i] = wireCode(binding.kind());
            callbacks[i] = binding.function();
        }
        return new HostBindings(modules, names, kinds, callbacks);
    }

    /** Wire codes shared with `HostFunctionKind::from_wire` in the Rust runtime. */
    private static int wireCode(HostFunctionBinding.Kind kind) {
        return switch (kind) {
            case INT2_INT -> 0;
            case LONG2_LONG -> 1;
            case DOUBLE2_DOUBLE -> 2;
            case INT2_VOID -> 3;
            case INT2_INT_WITH_MEMORY -> 4;
        };
    }

    /** Import module names, one per binding. */
    public String[] modules() {
        return modules;
    }

    /** Import function names, one per binding. */
    public String[] names() {
        return names;
    }

    /** Wire codes of {@link HostFunctionBinding.Kind}, one per binding. */
    public int[] kinds() {
        return kinds;
    }

    /** Java callback objects, one per binding. */
    public Object[] callbacks() {
        return callbacks;
    }
}
