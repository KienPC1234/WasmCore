package dev.wasmcore;

import java.util.ArrayDeque;
import java.util.Deque;
import java.util.Objects;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Consumer;
import java.util.function.Function;

/**
 * Lightweight, thread-safe pool of independent {@link WasmModule} instances backed by a
 * shared {@link CompiledModule}.
 *
 * <p>A single {@link WasmModule} serializes concurrent calls on its instance lock. For
 * multi-threaded workloads such as Minecraft chunk generation or async worker tasks,
 * borrow instances through {@link #withModule(Function)} or
 * {@link #withModuleVoid(Consumer)} so up to {@link #maxInstances()} calls execute in
 * parallel:
 * <pre>{@code
 * try (CompiledModule compiled = WasmCore.compileResource(loader, "assets/mymod/wasm/gen.wasm");
 *      WasmModulePool pool = WasmModulePool.create(compiled, WasmModuleOptions.trustedCompute(), 4)) {
 *     int value = pool.withModule(mod -> mod.callInt("compute", x, z));
 * }
 * }</pre>
 *
 * <p>Instances are created lazily on demand up to {@code maxInstances}. Closing the pool
 * immediately closes all idle instances, rejects new borrows with
 * {@link IllegalStateException}, and closes any in-flight instances as soon as their
 * owning task returns.
 */
public final class WasmModulePool implements AutoCloseable {

    /** Sensible default pool cap derived from available CPU cores. */
    private static final int DEFAULT_MAX_INSTANCES =
            Math.max(1, Math.min(8, Runtime.getRuntime().availableProcessors()));

    private final CompiledModule compiled;
    private final WasmModuleOptions options;
    private final int maxInstances;

    private final ReentrantLock lock = new ReentrantLock();
    private final Condition available = lock.newCondition();
    private final Deque<WasmModule> idle = new ArrayDeque<>();

    private int totalCreated;
    private boolean closed;

    private WasmModulePool(CompiledModule compiled, WasmModuleOptions options, int maxInstances) {
        this.compiled = Objects.requireNonNull(compiled, "compiled");
        this.options = Objects.requireNonNull(options, "options");
        if (maxInstances <= 0) {
            throw new IllegalArgumentException("maxInstances must be positive, got " + maxInstances);
        }
        this.maxInstances = maxInstances;
    }

    /**
     * Creates a pool with a default instance cap of {@code min(8, availableProcessors)}.
     *
     * @param compiled compiled module shared across pooled instances
     * @param options  options applied to every instantiated module
     * @return a new module pool owned by the caller
     * @throws NullPointerException if {@code compiled} or {@code options} is {@code null}
     */
    public static WasmModulePool create(CompiledModule compiled, WasmModuleOptions options) {
        return new WasmModulePool(compiled, options, DEFAULT_MAX_INSTANCES);
    }

    /**
     * Creates a pool allowing up to {@code maxInstances} concurrent module instances.
     *
     * @param compiled     compiled module shared across pooled instances
     * @param options      options applied to every instantiated module
     * @param maxInstances positive maximum number of live instances
     * @return a new module pool owned by the caller
     * @throws NullPointerException     if {@code compiled} or {@code options} is {@code null}
     * @throws IllegalArgumentException if {@code maxInstances} is zero or negative
     */
    public static WasmModulePool create(
            CompiledModule compiled,
            WasmModuleOptions options,
            int maxInstances) {
        return new WasmModulePool(compiled, options, maxInstances);
    }

    /**
     * Borrows an idle module instance (creating one if below {@link #maxInstances()}),
     * runs {@code task}, and always returns the instance to the pool.
     *
     * @param task callback executed with the borrowed module
     * @param <T>  task return type
     * @return the value returned by {@code task}
     * @throws NullPointerException  if {@code task} is {@code null}
     * @throws IllegalStateException if the pool is closed (or closed while waiting)
     */
    public <T> T withModule(Function<WasmModule, T> task) {
        Objects.requireNonNull(task, "task");
        WasmModule module = borrow();
        try {
            return task.apply(module);
        } finally {
            release(module);
        }
    }

    /**
     * Borrows an idle module instance, executes {@code task}, and always returns the
     * instance to the pool.
     *
     * @param task callback executed with the borrowed module
     * @throws NullPointerException  if {@code task} is {@code null}
     * @throws IllegalStateException if the pool is closed (or closed while waiting)
     */
    public void withModuleVoid(Consumer<WasmModule> task) {
        Objects.requireNonNull(task, "task");
        withModule(module -> {
            task.accept(module);
            return null;
        });
    }

    /**
     * Returns the maximum number of instances this pool may create.
     *
     * @return positive instance cap
     */
    public int maxInstances() {
        return maxInstances;
    }

    /**
     * Returns whether this pool has been closed.
     *
     * @return {@code true} after {@link #close()} has been called
     */
    public boolean isClosed() {
        lock.lock();
        try {
            return closed;
        } finally {
            lock.unlock();
        }
    }

    private WasmModule borrow() {
        boolean shouldCreate = false;
        lock.lock();
        try {
            while (true) {
                if (closed) {
                    throw new IllegalStateException("WasmModulePool is closed");
                }
                WasmModule existing = idle.pollFirst();
                if (existing != null) {
                    return existing;
                }
                if (totalCreated < maxInstances) {
                    totalCreated++;
                    shouldCreate = true;
                    break;
                }
                try {
                    available.await();
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new IllegalStateException("Interrupted while waiting for a pooled WasmModule", e);
                }
            }
        } finally {
            lock.unlock();
        }

        if (shouldCreate) {
            try {
                return compiled.newInstance(options);
            } catch (Throwable t) {
                lock.lock();
                try {
                    totalCreated--;
                    available.signal();
                } finally {
                    lock.unlock();
                }
                throw t;
            }
        }
        throw new IllegalStateException("Unreachable pool state");
    }

    private void release(WasmModule module) {
        boolean closeModule = false;
        lock.lock();
        try {
            if (closed || module.isClosed()) {
                totalCreated--;
                closeModule = !module.isClosed();
            } else {
                idle.addFirst(module);
                available.signal();
            }
        } finally {
            lock.unlock();
        }
        if (closeModule) {
            module.close();
        }
    }

    /**
     * Closes the pool, rejecting all subsequent borrows with {@link IllegalStateException}
     * and closing every idle instance immediately. Any instances currently in use are
     * closed as soon as their owning {@link #withModule} call returns.
     */
    @Override
    public void close() {
        Deque<WasmModule> toClose;
        lock.lock();
        try {
            if (closed) {
                return;
            }
            closed = true;
            toClose = new ArrayDeque<>(idle);
            idle.clear();
            totalCreated -= toClose.size();
            available.signalAll();
        } finally {
            lock.unlock();
        }
        RuntimeException firstError = null;
        for (WasmModule module : toClose) {
            try {
                module.close();
            } catch (RuntimeException e) {
                if (firstError == null) {
                    firstError = e;
                } else {
                    firstError.addSuppressed(e);
                }
            }
        }
        if (firstError != null) {
            throw firstError;
        }
    }
}
