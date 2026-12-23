#!/usr/bin/env python3
"""Parse publication-grade JMH JSON results and write benchmarks/results/SUMMARY.md."""

from __future__ import annotations

import json
import os
import platform
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RESULTS = Path(__file__).resolve().parent / "results"


def run_cmd(args: list[str]) -> str:
    try:
        out = subprocess.check_output(args, cwd=ROOT, stderr=subprocess.STDOUT, text=True)
        return out.strip()
    except Exception:
        return "unknown"


def detect_cpu_and_ram() -> tuple[str, str]:
    cpu = platform.processor() or "unknown"
    ram = "unknown"
    if platform.system() == "Windows":
        ps_cpu = run_cmd([
            "pwsh", "-NoProfile", "-Command",
            "(Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)"
        ])
        if ps_cpu and ps_cpu != "unknown":
            cpu = ps_cpu
        ps_ram = run_cmd([
            "pwsh", "-NoProfile", "-Command",
            "[math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB, 1)"
        ])
        if ps_ram and ps_ram != "unknown":
            ram = f"{ps_ram} GiB"
    return cpu, ram


def wasmtime_version() -> str:
    text = (ROOT / "rust-runtime" / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'wasmtime\s*=\s*\{[^}]*version\s*=\s*"([^"]+)"', text)
    return m.group(1) if m else "unknown"


def load_json(name: str) -> list[dict]:
    path = RESULTS / name
    if not path.is_file():
        return []
    return json.loads(path.read_text(encoding="utf-8"))


def metric(entry: dict, key: str) -> float | None:
    sec = entry.get("secondaryMetrics", {})
    for candidate in (key, f"·{key}"):
        if candidate in sec:
            val = sec[candidate].get("score")
            if isinstance(val, (int, float)):
                return float(val)
    return None


def ci_overlaps(a_score: float, a_err: float, b_score: float, b_err: float) -> bool:
    return (a_score - a_err) <= (b_score + b_err) and (b_score - b_err) <= (a_score + a_err)


def compare_avgt(candidate: dict, baseline: dict, base_label: str) -> str:
    c_s = float(candidate["primaryMetric"]["score"])
    c_e = float(candidate["primaryMetric"]["scoreError"])
    b_s = float(baseline["primaryMetric"]["score"])
    b_e = float(baseline["primaryMetric"]["scoreError"])
    if ci_overlaps(c_s, c_e, b_s, b_e):
        return f"inconclusive vs `{base_label}` (CIs overlap)"
    speedup = b_s / c_s
    rel_pct = (c_s - b_s) / b_s * 100.0
    if c_s < b_s:
        return f"{speedup:.2f}x faster ({abs(rel_pct):.1f}% faster than `{base_label}`)"
    return f"{1.0 / speedup:.2f}x slower ({rel_pct:.1f}% slower than `{base_label}`)"


def compare_thrpt(candidate: dict, baseline: dict, base_label: str) -> str:
    c_s = float(candidate["primaryMetric"]["score"])
    c_e = float(candidate["primaryMetric"]["scoreError"])
    b_s = float(baseline["primaryMetric"]["score"])
    b_e = float(baseline["primaryMetric"]["scoreError"])
    if ci_overlaps(c_s, c_e, b_s, b_e):
        return f"inconclusive vs `{base_label}` (CIs overlap)"
    ratio = c_s / b_s
    rel_pct = (c_s - b_s) / b_s * 100.0
    if c_s > b_s:
        return f"{ratio:.2f}x higher ({rel_pct:.1f}% higher than `{base_label}`)"
    return f"{1.0 / ratio:.2f}x lower ({abs(rel_pct):.1f}% lower than `{base_label}`)"


def format_rows(entries: list[dict], baseline_name: str | None = None, is_thrpt: bool = False) -> list[str]:
    by_name = {e["benchmark"].split(".")[-1]: e for e in entries}
    base = by_name.get(baseline_name) if baseline_name else None
    lines = [
        "| Benchmark | Score | 99.9% CI | Unit | Alloc (B/op) | GC Count | Notes |",
        "| :--- | ---: | ---: | :--- | ---: | ---: | :--- |",
    ]
    for e in entries:
        name = e["benchmark"].split(".")[-1]
        s = float(e["primaryMetric"]["score"])
        err = float(e["primaryMetric"]["scoreError"])
        unit = e["primaryMetric"]["scoreUnit"]
        alloc = metric(e, "gc.alloc.rate.norm")
        gc_cnt = metric(e, "gc.count")
        alloc_str = f"{alloc:,.1f}" if alloc is not None else "N/A"
        gc_str = f"{gc_cnt:.0f}" if gc_cnt is not None else "0"
        notes: list[str] = []
        if s > 0 and (err / s) > 0.10:
            notes.append(f"high variance ({err / s * 100:.1f}%)")
        if base is not None and name != baseline_name:
            notes.append(compare_thrpt(e, base, baseline_name) if is_thrpt else compare_avgt(e, base, baseline_name))
        lines.append(
            f"| `{name}` | {s:.4f} | ±{err:.4f} | `{unit}` | {alloc_str} | {gc_str} | {'; '.join(notes) or 'baseline'} |"
        )
    return lines


def main() -> None:
    sha = run_cmd(["git", "rev-parse", "--short", "HEAD"])
    dirty = "dirty" if run_cmd(["git", "status", "--porcelain"]) else "clean"
    cpu, ram = detect_cpu_and_ram()
    rustc = run_cmd(["rustc", "--version"])
    wt_ver = wasmtime_version()

    overhead = load_json("jmh-overhead-full.json")
    pathfind = load_json("jmh-pathfind-full.json")
    terrain = load_json("jmh-terrain-full.json")
    pool_t1 = load_json("jmh-pool-t1-full.json")
    pool_t2 = load_json("jmh-pool-t2-full.json")
    pool_t4 = load_json("jmh-pool-t4-full.json")

    # Combine pool files into jmh-pool-full.json for convenience.
    if pool_t1 or pool_t2 or pool_t4:
        (RESULTS / "jmh-pool-full.json").write_text(
            json.dumps(pool_t1 + pool_t2 + pool_t4, indent=2), encoding="utf-8"
        )

    jdk = "unknown"
    jvm_flags = "-Xms2g -Xmx2g -XX:+UseG1GC"
    for sample in (overhead, pathfind, terrain, pool_t1):
        if sample:
            jdk = f"{sample[0].get('vmName', '')} {sample[0].get('jdkVersion', '')} ({sample[0].get('vmVersion', '')})"
            break

    md: list[str] = [
        "# WasmCore Publication-Grade JMH Summary",
        "",
        "## Environment Metadata",
        "",
        "| Field | Value |",
        "| :--- | :--- |",
        f"| Git commit | `{sha}` ({dirty}) |",
        f"| OS | {platform.platform()} |",
        f"| CPU | {cpu} ({os.cpu_count()} logical cores) |",
        f"| RAM | {ram} |",
        f"| JDK | {jdk} |",
        f"| JVM flags | `{jvm_flags}` |",
        f"| Rust | `{rustc}` |",
        f"| Wasmtime | `{wt_ver}` |",
        "| Commands | `./gradlew :benchmarks:test`, `./gradlew :benchmarks:jmhAllFull` |",
        "| Notes | `wasmCoreCachedLoad` reads from a warm OS page cache across iterations. |",
        "",
    ]

    if overhead:
        md += ["## 1. Call & Buffer Overhead (`OverheadBenchmark`, 3 forks, 5x1s warmup, 8x1s meas)", ""]
        md += format_rows(overhead, baseline_name="callIntResolvedFast")
        md += [""]

    if pathfind:
        md += ["## 2. 3D Voxel A* Pathfinding (`PathfindingBenchmark`, 16 mazes/op, 3 forks, 5x2s warmup, 8x2s meas)", ""]
        md += format_rows(pathfind, baseline_name="javaIdiomatic")
        md += [""]

    if terrain:
        md += ["## 3. 3D Terrain + Cave (`TerrainBenchmark`, 16x256x16 chunk, `+simd128`, 3 forks, 5x2s warmup, 8x2s meas)", ""]
        md += format_rows(terrain, baseline_name="javaOptimized")
        md += [""]

    for label, dataset in (("1 Thread", pool_t1), ("2 Threads", pool_t2), ("4 Threads", pool_t4)):
        if dataset:
            md += [f"## 4. WasmModulePool Scaling — {label} (`PoolScalingBenchmark`, 4 mazes/op, thrpt ops/s)", ""]
            md += format_rows(dataset, baseline_name="javaIdiomatic", is_thrpt=True)
            md += [""]

    # Ready-to-paste README snippet
    md += [
        "## Ready-to-Paste README Snippet",
        "",
        "```markdown",
        "### Publication-Grade JMH Highlights (JDK 21, 3 forks, 5 warmup, 8 measurement, `-prof gc`)",
        "",
    ]
    if pathfind:
        by_name = {e["benchmark"].split(".")[-1]: e for e in pathfind}
        if "wasmCoreUnlimitedFuel" in by_name and "javaIdiomatic" in by_name:
            cmp_str = compare_avgt(by_name["wasmCoreUnlimitedFuel"], by_name["javaIdiomatic"], "javaIdiomatic")
            w_s = by_name["wasmCoreUnlimitedFuel"]["primaryMetric"]["score"]
            j_s = by_name["javaIdiomatic"]["primaryMetric"]["score"]
            md.append(f"- **3D Voxel A* (16 mazes/op):** `wasmCoreUnlimitedFuel` ({w_s:.2f} ms/op) vs `javaIdiomatic` ({j_s:.2f} ms/op): {cmp_str}.")
    if terrain:
        by_name = {e["benchmark"].split(".")[-1]: e for e in terrain}
        if "wasmCoreUnlimitedFuel" in by_name and "javaOptimized" in by_name:
            cmp_str = compare_avgt(by_name["wasmCoreUnlimitedFuel"], by_name["javaOptimized"], "javaOptimized")
            w_s = by_name["wasmCoreUnlimitedFuel"]["primaryMetric"]["score"]
            j_s = by_name["javaOptimized"]["primaryMetric"]["score"]
            md.append(f"- **3D Terrain (`16x256x16`, `+simd128`):** `wasmCoreUnlimitedFuel` ({w_s:.2f} ms/op) vs `javaOptimized` ({j_s:.2f} ms/op): {cmp_str}.")
        if "wasmCoreColdLoad" in by_name and "wasmCoreCachedLoad" in by_name:
            c_s = by_name["wasmCoreColdLoad"]["primaryMetric"]["score"]
            h_s = by_name["wasmCoreCachedLoad"]["primaryMetric"]["score"]
            md.append(f"- **AOT Disk Cache:** cold compile `{c_s:.2f} ms/op` -> cached deserialize `{h_s:.2f} ms/op` ({c_s / h_s:.1f}x faster, warm OS page cache).")
    md += [
        "```",
        "",
    ]

    out_path = RESULTS / "SUMMARY.md"
    RESULTS.mkdir(parents=True, exist_ok=True)
    out_path.write_text("\n".join(md), encoding="utf-8")
    print(f"Wrote {out_path}")


if __name__ == "__main__":
    main()
