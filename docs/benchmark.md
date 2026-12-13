# Benchmark: Python (0.3.0) vs Rust (0.4.0)

Measured on 2026-12-13, Apple M4 (10 cores, 16 GB), macOS 27.2.1, APFS.
The Python side is `tidymac.py` from commit `cf73703` on Python 3.11.7 with
Textual 8.2.8; the Rust side is the release build from this branch (rustc
1.100.1, LTO). Both ran back to back on the same machine and the same home
directory, via [hyperfine](https://github.com/sharkdp/hyperfine) with a warm-up
run, and again in the reverse order to check for drift.

Every run is `--dry-run`: it sizes everything and deletes nothing, so the
numbers cover discovery, globbing, the filesystem walks and the report, not
deletion speed. Both versions found the same 101 tasks with the same statuses
and notes, and per-task bytes/files agree except where the disk itself
changed between runs.

## Results

| What | Python | Rust | |
|---|---:|---:|---|
| Full run, `--headless --dry-run` | 26.22 s ± 0.09 | 7.15 s ± 0.25 | **3.7× faster** |
| Same, reverse order | 26.22 s ± 0.14 | 8.33 s ± 1.78 | 3.1× faster |
| CPU time in user space, full run | 2.90 s | 0.73 s | 4.0× less |
| Peak memory, full run | 67 MB | 47 MB | 1.4× less |
| Startup (`--help`) | 124 ms | 3.0 ms | 41× faster |
| `--apps` | 5.94 s | 1.26 s | 4.7× faster |
| `--dry-run --orphans` | 1.02 s | 0.61 s | 1.7× faster |
| What you install | 15.6 MB of site-packages + 136 KB script | 3.5 MB binary | 4.5× smaller |

Kernel time stays about the same or slightly higher (21 s vs 26 s summed over
all threads): the work is the same metadata, read by more threads at once.

## Where the time went

The slowest tasks of a Python run were three walks over the whole home
directory, all running at once on one interpreter: Root-owned Files 26.1 s,
Stale node_modules 21.5 s, .DS_Store & Cruft 21.5 s. The rest of the 101 tasks
finished within 3 s.

What changed in the Rust version, each measured on its own:

1. **Parallel walks.** Every tree walk fans out one directory per work item
   on a thread pool sized to the cores. More threads than cores made it slower
   (14.5 s at 8 threads, 20 s at 16): past that point the kernel's metadata
   locks are the bottleneck, not the CPU.
2. **Bulk directory reads on macOS.** `getattrlistbulk(2)` returns name,
   type, owner, size and times for hundreds of entries per syscall, where
   `readdir` + `lstat` costs one syscall per entry. Full run: 14.5 s ± 4.6 →
   11.7 s ± 0.4. Root-owned Files alone: 5.5 s → 2.5 s. Linux and volumes
   that refuse bulk reads fall back to `readdir` + `lstat`.
3. **A separate pool for whole-tree scans.** On the shared pool, the endless
   supply of subdirectories from the big walks kept every worker busy, and a
   three-file cleanup waited behind them: every task reported ~15 s. With the
   home-wide scans on their own pool, small tasks finish in under a second.
4. **One walk of `$HOME` instead of two.** The cruft sweep and the stale
   `node_modules` report walked the same tree at the same time. They now share
   one read-only walk, and each acts on its own part afterwards. Full run:
   ~12 s → ~7–8 s.

Named locks are unchanged (Homebrew, path prefixes), so tasks that must not
overlap still don't.

## Reproduce

```sh
cargo build --release
git show cf73703:tidymac.py > /tmp/tidymac-py.py   # needs Python 3.11+ with textual
hyperfine -N -w 1 -r 5 \
  -n python 'python3 /tmp/tidymac-py.py --headless --dry-run --no-report' \
  -n rust   './target/release/tidymac --headless --dry-run --no-report'
```

Dry runs write nothing with `--no-report`. Without it, each run adds a report
to `~/.local/state/tidymac/`, which keeps only the last 20.
