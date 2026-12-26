# CLI, .NET and Go performance

Local snapshot on Apple silicon, macOS 27.0.1, Rust 1.100, .NET SDK 10.0.102 and Go 1.25.7. All three front ends used the same release engine, the same HTML and the same local Arial fonts. These numbers describe this machine and workload. Measure your own templates before sizing a service.

## Starting a process

One invoice per launch, including runtime startup, font reads and file I/O. The driver rotated the order of the three processes and measured 30 launches each after two warmups. The OS file cache was warm. The C# timings include starting the .NET runtime.

| Client | Median ms/request | p95 ms/request | PDFs/s | CPU ms/PDF | Peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| CLI | 11.491 | 16.263 | 87 | 23.121 | 18.8 |
| C# | 48.221 | 60.515 | 21 | 58.100 | 57.3 |
| Go | 12.596 | 17.276 | 79 | 24.470 | 21.3 |

## CLI batch mode

Each row summarizes five independent 128-file batches. Latencies are total elapsed time divided by 128 for each batch. The p95 is the slowest batch average in this small sample. These values include process launch and file I/O and do not measure individual request latency.

| Client | Median ms/PDF | p95 ms/PDF | PDFs/s | CPU ms/PDF | Peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| invoice | 0.835 | 2.100 | 1,197 | 1.001 | 19.0 |
| 64 rows | 2.003 | 2.586 | 499 | 2.192 | 21.7 |

## Warm in-process rendering

A single renderer serves all workers in a process. Each worker makes eight warmup calls. Five measured runs per configuration each render 512 invoices or 128 longer documents using 16 different invoice numbers. The 19,200 timed results matched CLI bytes. The timer includes converting input to UTF-8 when needed, copying the result and comparing its bytes. File reads, font setup and process startup are outside the warm timer.

### Example invoice

| Client | Median ms/request | p95 ms/request | PDFs/s | CPU ms/PDF | Peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| C# × 1 | 0.463 | 1.095 | 1,818 | 0.549 | 71.3 |
| Go × 1 | 0.422 | 1.005 | 1,822 | 0.539 | 29.5 |
| C# × 4 | 0.731 | 1.643 | 4,224 | 0.829 | 78.0 |
| Go × 4 | 1.081 | 2.384 | 3,114 | 1.040 | 37.5 |
| C# × 8 | 1.049 | 2.146 | 6,621 | 0.868 | 84.7 |
| Go × 8 | 1.052 | 2.976 | 5,530 | 1.011 | 46.2 |

### 64-row invoice

| Client | Median ms/request | p95 ms/request | PDFs/s | CPU ms/PDF | Peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| C# × 1 | 1.827 | 3.510 | 496 | 2.037 | 72.1 |
| Go × 1 | 1.759 | 3.494 | 508 | 1.962 | 30.0 |
| C# × 4 | 2.204 | 4.183 | 1,468 | 2.458 | 81.6 |
| Go × 4 | 2.274 | 4.851 | 1,462 | 2.539 | 39.2 |
| C# × 8 | 3.623 | 7.121 | 1,731 | 3.063 | 92.4 |
| Go × 8 | 3.332 | 6.772 | 1,943 | 3.141 | 53.3 |

The latency columns pool individual calls across runs. Throughput and CPU per PDF are medians of the run-level rates. Peak RSS is the median of process high-water marks and includes the host runtime, test fixtures, reference outputs and native allocations. It is not incremental renderer memory. The Go race detector separately checks Go-side access. It cannot establish native Rust thread safety.

Use the [benchmark instructions](README.md#reproduce-the-comparison) to repeat the test. Choose worker counts based on tail latency and CPU budget as well as throughput.
