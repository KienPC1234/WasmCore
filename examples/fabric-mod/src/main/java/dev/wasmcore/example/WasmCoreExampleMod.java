package dev.wasmcore.example;

import com.mojang.brigadier.arguments.IntegerArgumentType;
import dev.wasmcore.WasiOptions;
import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmExecutionException;
import dev.wasmcore.WasmModule;
import dev.wasmcore.WasmModuleOptions;
import net.fabricmc.api.ModInitializer;
import net.fabricmc.fabric.api.command.v2.CommandRegistrationCallback;
import net.fabricmc.fabric.api.event.lifecycle.v1.ServerLifecycleEvents;
import net.fabricmc.loader.api.FabricLoader;
import net.minecraft.block.BlockState;
import net.minecraft.block.Blocks;
import net.minecraft.server.command.CommandManager;
import net.minecraft.server.world.ServerWorld;
import net.minecraft.text.Text;
import net.minecraft.util.math.BlockPos;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;

/**
 * Minimal Fabric mod showing how to embed and invoke a WebAssembly module using WasmCore.
 */
public final class WasmCoreExampleMod implements ModInitializer {

    public static final String MOD_ID = "wasmcore_example";
    private static final Logger LOGGER = LoggerFactory.getLogger(MOD_ID);

    private static final byte[] ADD_WAT = """
            (module
              (func (export "add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.add))
            """.getBytes(StandardCharsets.UTF_8);

    private WasmModule module;
    private WasmModule terrainModule;
    private Path terrainWasmPath;

    @Override
    public void onInitialize() {
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withFuelLimit(1_000_000)
                .withTimeout(Duration.ofMillis(200))
                .withMemoryLimitBytes(16L * 1024 * 1024)
                .withWasi(WasiOptions.defaults()
                        .withCaptureOutput(true)
                        .withMaxOutputBytes(16 * 1024));

        this.module = WasmCore.loadModule(ADD_WAT, options);
        this.terrainWasmPath = FabricLoader.getInstance()
                .getConfigDir()
                .resolve("wasmcore")
                .resolve("terrain_wasm.wasm");
        LOGGER.info("Loaded WasmCore example module (handle={})", module.handle());

        CommandRegistrationCallback.EVENT.register((dispatcher, registryAccess, environment) -> {
            dispatcher.register(CommandManager.literal("wasmadd")
                    .then(CommandManager.argument("a", IntegerArgumentType.integer())
                            .then(CommandManager.argument("b", IntegerArgumentType.integer())
                                    .executes(ctx -> {
                                        int a = IntegerArgumentType.getInteger(ctx, "a");
                                        int b = IntegerArgumentType.getInteger(ctx, "b");
                                        try {
                                            int result = module.callInt("add", a, b);
                                            ctx.getSource().sendFeedback(
                                                    () -> Text.literal("wasm add(" + a + ", " + b + ") = " + result),
                                                    false);
                                            return result;
                                        } catch (WasmExecutionException e) {
                                            ctx.getSource().sendError(Text.literal("Wasm error: " + e.getMessage()));
                                            return 0;
                                        }
                                    }))));

            dispatcher.register(CommandManager.literal("wasmterrain")
                    .requires(src -> src.hasPermissionLevel(2))
                    .executes(ctx -> {
                        if (!ensureTerrainLoaded()) {
                            ctx.getSource().sendError(Text.literal(
                                    "Missing terrain module at " + terrainWasmPath));
                            return 0;
                        }
                        ServerWorld world = ctx.getSource().getWorld();
                        BlockPos origin = BlockPos.ofFloored(ctx.getSource().getPosition());
                        int chunkX = origin.getX() >> 4;
                        int chunkZ = origin.getZ() >> 4;

                        byte[] input = ByteBuffer.allocate(16)
                                .order(ByteOrder.LITTLE_ENDIAN)
                                .putLong(0, world.getSeed())
                                .putInt(8, chunkX)
                                .putInt(12, chunkZ)
                                .array();

                        try {
                            long startNs = System.nanoTime();
                            byte[] blocks = terrainModule.callBytes("generate_chunk", input);
                            long elapsedUs = (System.nanoTime() - startNs) / 1_000L;
                            long fuel = terrainModule.lastConsumedFuel();

                            // Place a 16x16x64 sample slice centered vertically around the player.
                            BlockPos.Mutable pos = new BlockPos.Mutable();
                            int baseX = chunkX << 4;
                            int baseZ = chunkZ << 4;
                            int startY = 32;
                            for (int y = 0; y < 64; y++) {
                                int srcY = startY + y;
                                for (int z = 0; z < 16; z++) {
                                    for (int x = 0; x < 16; x++) {
                                        byte id = blocks[(srcY * 16 + z) * 16 + x];
                                        BlockState state = mapBlockId(id);
                                        pos.set(baseX + x, origin.getY() + y, baseZ + z);
                                        world.setBlockState(pos, state, 2);
                                    }
                                }
                            }

                            ctx.getSource().sendFeedback(
                                    () -> Text.literal("WasmCore terrain chunk (" + chunkX + "," + chunkZ
                                            + ") generated in " + (elapsedUs / 1000.0) + " ms (fuel=" + fuel + ")"),
                                    false);
                            return 1;
                        } catch (WasmExecutionException e) {
                            ctx.getSource().sendError(Text.literal("Terrain error: " + e.getMessage()));
                            return 0;
                        }
                    }));

            dispatcher.register(CommandManager.literal("wasmreload")
                    .requires(src -> src.hasPermissionLevel(2))
                    .executes(ctx -> {
                        if (terrainModule == null || terrainModule.isClosed()) {
                            if (ensureTerrainLoaded()) {
                                ctx.getSource().sendFeedback(
                                        () -> Text.literal("Loaded terrain_wasm.wasm"), false);
                                return 1;
                            }
                            ctx.getSource().sendError(Text.literal(
                                    "Missing terrain module at " + terrainWasmPath));
                            return 0;
                        }
                        try {
                            boolean swapped = terrainModule.hotReload();
                            ctx.getSource().sendFeedback(
                                    () -> Text.literal("terrain_wasm.wasm hot-reload: " + (swapped ? "OK" : "skipped")),
                                    false);
                            return swapped ? 1 : 0;
                        } catch (WasmExecutionException e) {
                            ctx.getSource().sendError(Text.literal("Hot-reload failed: " + e.getMessage()));
                            return 0;
                        }
                    }));
        });

        ServerLifecycleEvents.SERVER_STOPPING.register(server -> closeModule());
    }

    private boolean ensureTerrainLoaded() {
        if (terrainModule != null && !terrainModule.isClosed()) {
            return true;
        }
        if (!Files.isRegularFile(terrainWasmPath)) {
            return false;
        }
        WasmModuleOptions opts = WasmModuleOptions.defaults()
                .withFuelLimit(500_000_000L)
                .withTimeout(Duration.ofSeconds(2))
                .withMemoryLimitBytes(32L * 1024 * 1024)
                .withCacheDirectory(terrainWasmPath.getParent().resolve("aot-cache"));
        this.terrainModule = WasmCore.loadModule(terrainWasmPath, opts);
        return true;
    }

    private static BlockState mapBlockId(byte id) {
        return switch (id) {
            case 1 -> Blocks.STONE.getDefaultState();
            case 2 -> Blocks.DIRT.getDefaultState();
            case 3 -> Blocks.GRASS_BLOCK.getDefaultState();
            case 4 -> Blocks.WATER.getDefaultState();
            default -> Blocks.AIR.getDefaultState();
        };
    }

    private void closeModule() {
        if (terrainModule != null && !terrainModule.isClosed()) {
            terrainModule.close();
            LOGGER.info("Closed WasmCore terrain module");
        }
        if (module != null && !module.isClosed()) {
            module.close();
            LOGGER.info("Closed WasmCore example module");
        }
    }
}
