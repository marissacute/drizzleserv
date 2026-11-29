# Benchmarks

Measured Nov 29, 2026. T13 and T14.

## Setup

| | |
| --- | --- |
| CPU | AMD Ryzen 5 5600X, 6 cores / 12 threads |
| Memory | 16 GB |
| System | WSL2, Linux 6.18.58.1-microsoft-standard-WSL2, x86_64 |
| Rust | 1.90.0 |
| Build | release profile: `lto = true`, `codegen-units = 1`, panics unwind |
| Load tool | oha 1.17.0 |

The load tool and the server ran on the same machine and competed for the same CPU.
Treat these as relative numbers, not a prediction of a production server.

Content: `tests/fixtures/POKEDEX.md` (458 KiB), the same file repeated three times
(1.4 MB), and a 100 KB static CSS file. The server listened on `127.0.0.1:18080`
with `RUST_LOG=warn`, `markdown.max_concurrent_renders: 2` and `cache.max_mb: 64`.
Cached runs used `cache.enabled: true` after one warm-up request per page; the
uncached run used `cache.enabled: false`.

Command for every case, three runs each; the table shows the median run:

```bash
oha -c 50 -z 10s http://127.0.0.1:18080/POKEDEX.md
```

oha sends `Accept-Encoding: gzip` by default and decodes the response.

## Results

| Case | Requests/sec | p50 | p99 |
| --- | ---: | ---: | ---: |
| Cached, gzipped POKEDEX.md | 22,721 | 2.05 ms | 4.79 ms |
| Cached, gzipped POKEDEX x3 (1.4 MB) | 13,174 | 3.48 ms | 9.23 ms |
| Uncached, gzipped POKEDEX.md | 133 | 389 ms | 404 ms |
| Static 100 KB CSS, gzip on the fly | 1,109 | 44.2 ms | 48.6 ms |
| Static 100 KB CSS, no compression | 5,720 | 8.38 ms | 19.2 ms |

The uncached run is limited by `markdown.max_concurrent_renders: 2`; 50
connections queue behind two renders. The static file is slower with gzip because
tower-http compresses it on every request, while the Markdown page's gzip copy is
compressed once and cached. The last row uses `--disable-compression` and shows
the cost of that per-request compression.

## Memory

| Case | Peak resident (VmHWM) |
| --- | ---: |
| Cached server, after all cached runs | 36,184 kB (~35 MiB) |
| Uncached server, after the uncached run | 36,004 kB (~35 MiB) |
| Render-only benchmark process | 28,600 kB (~28 MiB) |

The two cached benchmark pages occupy about 6 MB, well under the 64 MB cap.

## Render microbenchmark

```bash
cargo test --release -- --ignored --nocapture benchmark_pokedex_render
```

Median of 51 runs:

| File | Render time |
| --- | ---: |
| POKEDEX.md (458 KiB) | 6.18 ms |
| POKEDEX x3 (1.4 MB) | 18.67 ms |

## SIMD

pulldown-cmark's `simd` feature was tried and removed. With it, the same
microbenchmark measured 6.96 ms and 20.99 ms, slower than without it.

## Target

The proposed target was p99 under 10 ms for the cached, gzipped POKEDEX.md at 50
local connections. This machine measured 4.79 ms, so the target is met locally.
It remains a goal, not a production guarantee: network, TLS and a busier server
change the picture.
