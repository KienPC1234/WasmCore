package dev.wasmcore.example;

import com.mojang.brigadier.arguments.IntegerArgumentType;
import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmExecutionException;
import dev.wasmcore.WasmModule;
import dev.wasmcore.WasmModuleOptions;
import dev.wasmcore.WasmValType;
import net.minecraft.commands.Commands;
import net.minecraft.network.chat.Component;
import net.neoforged.bus.api.IEventBus;
import net.neoforged.fml.common.Mod;
import net.neoforged.neoforge.common.NeoForge;
import net.neoforged.neoforge.event.RegisterCommandsEvent;
import net.neoforged.neoforge.event.server.ServerStoppingEvent;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.List;

/**
 * Minimal NeoForge mod demonstrating dynamic-signature host functions ({@code (x, y, z) -> i32})
 * and hot reloading with WasmCore.
 */
@Mod(WasmCoreNeoForgeExampleMod.MOD_ID)
public final class WasmCoreNeoForgeExampleMod {

    public static final String MOD_ID = "wasmcore_neoforge_example";
    private static final Logger LOGGER = LoggerFactory.getLogger(MOD_ID);

    private static final byte[] GUEST_WAT = """
            (module
              (import "mc" "record_pos" (func $record_pos (param i32 i32 i32) (result i32)))
              (func (export "visit") (param i32 i32 i32) (result i32)
                local.get 0
                local.get 1
                local.get 2
                call $record_pos))
            """.getBytes(StandardCharsets.UTF_8);

    private final WasmModule module;

    public WasmCoreNeoForgeExampleMod(IEventBus modEventBus) {
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withFuelLimit(1_000_000)
                .withTimeout(Duration.ofMillis(200))
                .withMemoryLimitBytes(16L * 1024 * 1024)
                .withDynamicHostFunction(
                        "mc", "record_pos",
                        List.of(WasmValType.I32, WasmValType.I32, WasmValType.I32),
                        List.of(WasmValType.I32),
                        (ctx, args) -> {
                            int x = (Integer) args[0];
                            int y = (Integer) args[1];
                            int z = (Integer) args[2];
                            LOGGER.info("Guest visited position ({}, {}, {})", x, y, z);
                            return new Object[]{x + y + z};
                        });

        this.module = WasmCore.loadModule(GUEST_WAT, options);
        LOGGER.info("Loaded WasmCore NeoForge example module (handle={})", module.handle());

        NeoForge.EVENT_BUS.addListener(this::onRegisterCommands);
        NeoForge.EVENT_BUS.addListener(this::onServerStopping);
    }

    private void onRegisterCommands(RegisterCommandsEvent event) {
        event.getDispatcher().register(
                Commands.literal("wasmvisit")
                        .then(Commands.argument("x", IntegerArgumentType.integer())
                                .then(Commands.argument("y", IntegerArgumentType.integer())
                                        .then(Commands.argument("z", IntegerArgumentType.integer())
                                                .executes(ctx -> {
                                                    int x = IntegerArgumentType.getInteger(ctx, "x");
                                                    int y = IntegerArgumentType.getInteger(ctx, "y");
                                                    int z = IntegerArgumentType.getInteger(ctx, "z");
                                                    try {
                                                        Object[] result = module.call("visit", x, y, z);
                                                        int sum = (Integer) result[0];
                                                        ctx.getSource().sendSuccess(
                                                                () -> Component.literal("wasm visit checksum = " + sum),
                                                                false);
                                                        return sum;
                                                    } catch (WasmExecutionException e) {
                                                        ctx.getSource().sendFailure(
                                                                Component.literal("Wasm error: " + e.getMessage()));
                                                        return 0;
                                                    }
                                                })))));

        event.getDispatcher().register(
                Commands.literal("wasmreload")
                        .executes(ctx -> {
                            try {
                                boolean reloaded = module.hotReload(GUEST_WAT);
                                ctx.getSource().sendSuccess(
                                        () -> Component.literal("WasmCore reload: " + reloaded),
                                        false);
                                return reloaded ? 1 : 0;
                            } catch (WasmExecutionException e) {
                                ctx.getSource().sendFailure(
                                        Component.literal("Reload failed: " + e.getMessage()));
                                return 0;
                            }
                        }));
    }

    private void onServerStopping(ServerStoppingEvent event) {
        if (!module.isClosed()) {
            module.close();
            LOGGER.info("Closed WasmCore NeoForge example module");
        }
    }
}
