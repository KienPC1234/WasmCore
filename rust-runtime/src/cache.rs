//! Optional on-disk AOT cache for compiled Wasmtime [`Module`]s.
//!
//! Uses a pure-Rust FIPS 180-4 SHA-256 implementation so the native runtime adds no extra
//! crate dependencies. Cache keys combine:
//!
//! * Raw WebAssembly input bytes
//! * Wasmtime dependency spec from `Cargo.toml` and runtime crate version
//! * Target OS and architecture
//! * Wasmtime engine compatibility, including the fuel mode
//!
//! Writes are atomic (`temp file -> sync_all -> rename`). Deserialization errors or
//! corrupted files fall back silently to normal compilation and overwrite the bad entry.

use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use wasmtime::{Engine, Module};

use crate::{from_wasmtime, load_failure, wasmtime_dependency_line};

const CACHE_SCHEMA_VERSION: &str = "v3";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Reads the Wasmtime dependency specification from the manifest embedded at build time
/// so any Wasmtime version bump automatically invalidates stale cache entries.
fn wasmtime_version_tag() -> &'static str {
    wasmtime_dependency_line(include_str!("../Cargo.toml")).unwrap_or("wasmtime=unknown")
}

/// Computes the hex-encoded SHA-256 cache key for `(wasm_bytes, engine flags, platform)`.
pub(crate) fn cache_key_hex(engine: &Engine, wasm_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"wasmcore-aot-cache:");
    hasher.update(CACHE_SCHEMA_VERSION.as_bytes());
    hasher.update(b"\n");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\n");
    hasher.update(wasmtime_version_tag().as_bytes());
    hasher.update(b"\n");
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update(b"-");
    hasher.update(std::env::consts::ARCH.as_bytes());
    hasher.update(b"\n");
    engine.precompile_compatibility_hash().hash(&mut hasher);
    hasher.update(b"\n");
    hasher.update(&(wasm_bytes.len() as u64).to_le_bytes());
    hasher.update(wasm_bytes);
    let digest = hasher.finalize();

    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn cache_file_path(cache_dir: &Path, key_hex: &str) -> PathBuf {
    cache_dir.join(format!("{key_hex}.cwasm"))
}

fn write_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("module.cwasm");
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Loads a module from `cache_dir` when present and valid; otherwise compiles normally
/// and atomically persists the serialized artifact into `cache_dir`.
pub(crate) fn compile_with_optional_cache(
    engine: &Engine,
    wasm_bytes: &[u8],
    max_module_bytes: usize,
    cache_dir: Option<&Path>,
) -> Result<Module> {
    if max_module_bytes == 0 {
        return Err(load_failure("maxModuleBytes must be greater than zero"));
    }
    if wasm_bytes.len() > max_module_bytes {
        return Err(load_failure(format!(
            "module is too large: {} bytes exceeds the configured limit of {} bytes",
            wasm_bytes.len(),
            max_module_bytes
        )));
    }

    let cache_path = cache_dir.map(|dir| cache_file_path(dir, &cache_key_hex(engine, wasm_bytes)));
    if let Some(ref path) = cache_path {
        if let Ok(cached_bytes) = fs::read(path) {
            if !cached_bytes.is_empty() {
                // SAFETY: The cache file is managed by WasmCore under an application-chosen
                // cache directory and keyed by SHA-256 of the wasm input, Wasmtime version,
                // OS/arch, and engine flags. Invalid/corrupted entries fail deserialization
                // cleanly and trigger a silent recompile + atomic overwrite below.
                if let Ok(module) = unsafe { Module::deserialize(engine, &cached_bytes) } {
                    return Ok(module);
                }
            }
        }
    }

    let module = from_wasmtime(Module::new(engine, wasm_bytes))
        .map_err(|error| load_failure(format!("failed to compile WebAssembly module: {error:#}")))?;

    if let Some(ref path) = cache_path {
        if let Ok(serialized) = module.serialize() {
            let _ = write_atomic(path, &serialized);
        }
    }

    Ok(module)
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust SHA-256 (FIPS 180-4)
// ---------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[derive(Clone)]
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

impl Hasher for Sha256 {
    fn write(&mut self, bytes: &[u8]) {
        self.update(bytes);
    }

    fn finish(&self) -> u64 {
        // Leave the running digest intact for subsequent writes or full finalization.
        let digest = self.clone().finalize();
        u64::from_be_bytes(digest[..8].try_into().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        let mut h = Sha256::new();
        h.update(b"");
        assert_eq!(
            hex(&h.finalize()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let mut h = Sha256::new();
        h.write(b"a");
        assert_eq!(h.finish(), 0xca978112ca1bbdca);
        h.write(b"bc");
        assert_eq!(
            hex(&h.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn cache_key_changes_with_bytes() {
        let k1 = cache_key_hex(crate::engine().unwrap(), b"(module)");
        let k2 = cache_key_hex(crate::engine().unwrap(), b"(module )");
        assert_ne!(k1, k2);
        assert_eq!(k1.len(), 64);
    }

    #[test]
    fn cache_key_changes_with_fuel_mode() {
        let bytes = b"(module)";
        assert_ne!(
            cache_key_hex(crate::engine_for(1, false).unwrap(), bytes),
            cache_key_hex(crate::engine_for(0, false).unwrap(), bytes)
        );
    }

    #[test]
    fn cache_key_changes_with_debug_mode() {
        let bytes = b"(module)";
        assert_ne!(
            cache_key_hex(crate::engine_for(1, false).unwrap(), bytes),
            cache_key_hex(crate::engine_for(1, true).unwrap(), bytes)
        );
        assert_ne!(
            cache_key_hex(crate::engine_for(0, false).unwrap(), bytes),
            cache_key_hex(crate::engine_for(0, true).unwrap(), bytes)
        );
    }

    #[test]
    fn cache_roundtrip_and_corrupt_recovery() {
        let engine = crate::engine().unwrap();
        let temp_dir = std::env::temp_dir().join(format!(
            "wasmcore-cache-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);

        let wat = b"(module (func (export \"answer\") (result i32) i32.const 42))";
        let _m1 = compile_with_optional_cache(engine, wat, 1024 * 1024, Some(&temp_dir)).unwrap();
        let path = cache_file_path(&temp_dir, &cache_key_hex(engine, wat));
        assert!(path.is_file(), "cache file should be created");

        // Hit existing cache entry.
        let _m2 = compile_with_optional_cache(engine, wat, 1024 * 1024, Some(&temp_dir)).unwrap();

        // Corrupt cache file; should silently recompile and overwrite.
        fs::write(&path, b"corrupted-not-a-cwasm").unwrap();
        let _m3 = compile_with_optional_cache(engine, wat, 1024 * 1024, Some(&temp_dir)).unwrap();
        assert_ne!(fs::read(&path).unwrap(), b"corrupted-not-a-cwasm");

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
